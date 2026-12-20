//! Event-Driven JARVIS Triggers Engine (`~/.porcupine-rs/triggers.json`).
//!
//! Extends Porcupine's proactivity beyond fixed cron times with three real
//! event-driven watchers that cost **zero LLM tokens** until a real state change
//! is detected:
//! - `file_watch`: watches a file or directory for mtime/size changes
//! - `cmd_watch`: runs a local check command and fires when output/exit status changes
//! - `mcp_poll`: polls any connected MCP tool (e.g. Gmail unread, Google Calendar
//!   upcoming events, Notion inbox) and fires only when the response changes

use crate::mcp::McpManager;
use chrono::{DateTime, Utc};
use porcupine_core::{PorcupineError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

/// Kind of event trigger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TriggerKind {
    /// Watch a file or directory for mtime/size changes.
    FileWatch { path: String },
    /// Run a local shell check command and fire when stdout/exit status changes.
    CmdWatch { command: String },
    /// Poll a connected MCP server tool and fire when its result changes.
    McpPoll {
        server: String,
        tool: String,
        #[serde(default)]
        arguments: Value,
    },
}

impl TriggerKind {
    pub fn label(&self) -> String {
        match self {
            TriggerKind::FileWatch { path } => format!("file_watch({path})"),
            TriggerKind::CmdWatch { command } => format!("cmd_watch({command})"),
            TriggerKind::McpPoll { server, tool, .. } => format!("mcp_poll({server}/{tool})"),
        }
    }
}

/// One persisted event trigger record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TriggerRecord {
    pub id: String,
    pub name: String,
    pub kind: TriggerKind,
    /// Minimum seconds between checks (default 300 = 5 min).
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
    /// Optional standing instruction describing how to summarize/act on changes.
    #[serde(default)]
    pub prompt: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub last_checked_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_fired_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_state_hash: Option<u64>,
    #[serde(default)]
    pub fire_count: u64,
}

fn default_interval_secs() -> u64 {
    300
}

fn default_true() -> bool {
    true
}

/// Payload emitted when a trigger detects a real change.
#[derive(Debug, Clone)]
pub struct TriggeredEvent {
    pub trigger_id: String,
    pub trigger_name: String,
    pub summary: String,
    pub prompt: String,
}

/// Disk-backed trigger registry (`<home>/triggers.json`).
#[derive(Debug, Clone)]
pub struct TriggerStore {
    path: PathBuf,
}

impl TriggerStore {
    pub fn new(home_dir: &Path) -> Self {
        Self {
            path: home_dir.join("triggers.json"),
        }
    }

    pub fn load(&self) -> Vec<TriggerRecord> {
        let Ok(raw) = std::fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, records: &[TriggerRecord]) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| PorcupineError::Io(format!("create triggers dir: {e}")))?;
        }
        let body = serde_json::to_string_pretty(records)
            .map_err(|e| PorcupineError::Io(format!("serialize triggers: {e}")))?;
        let tmp = self.path.with_extension(format!(
            "json.{}.{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&tmp, body.as_bytes())
            .map_err(|e| PorcupineError::Io(format!("write triggers tmp: {e}")))?;
        std::fs::rename(&tmp, &self.path)
            .map_err(|e| PorcupineError::Io(format!("rename triggers: {e}")))?;
        Ok(())
    }

    pub fn add(
        &self,
        name: String,
        kind: TriggerKind,
        interval_secs: u64,
        prompt: String,
    ) -> Result<TriggerRecord> {
        let mut list = self.load();
        let id = uuid::Uuid::new_v4().to_string()[..8].to_string();
        let rec = TriggerRecord {
            id,
            name,
            kind,
            interval_secs: interval_secs.max(10),
            prompt,
            enabled: true,
            last_checked_at: None,
            last_fired_at: None,
            last_state_hash: None,
            fire_count: 0,
        };
        list.push(rec.clone());
        self.save(&list)?;
        Ok(rec)
    }

    pub fn remove(&self, id_or_name: &str) -> Result<bool> {
        let needle = id_or_name.trim();
        if needle.is_empty() {
            return Ok(false);
        }
        let mut list = self.load();
        let before = list.len();
        list.retain(|r| {
            !r.id.eq_ignore_ascii_case(needle)
                && !r.id.starts_with(needle)
                && !r.name.eq_ignore_ascii_case(needle)
        });
        let removed = list.len() < before;
        if removed {
            self.save(&list)?;
        }
        Ok(removed)
    }

    /// Evaluate all due enabled triggers (or one specific trigger when `only_id` is set).
    /// First observation baselines `last_state_hash` silently so adding a trigger
    /// doesn't spam a false alert; subsequent state changes emit [`TriggeredEvent`]s.
    pub async fn evaluate_due(
        &self,
        mcp: Option<&Arc<Mutex<McpManager>>>,
        only_id: Option<&str>,
        force: bool,
    ) -> Vec<TriggeredEvent> {
        let mut list = self.load();
        let now = Utc::now();
        let mut fired = Vec::new();
        let mut dirty = false;

        for rec in &mut list {
            if let Some(target) = only_id {
                if !rec.id.starts_with(target) && !rec.name.eq_ignore_ascii_case(target) {
                    continue;
                }
            } else if !rec.enabled {
                continue;
            }
            if !force {
                if let Some(last) = rec.last_checked_at {
                    let elapsed = (now - last).num_seconds().max(0) as u64;
                    if elapsed < rec.interval_secs {
                        continue;
                    }
                }
            }

            let Some((state_hash, summary)) = probe_trigger(&rec.kind, mcp).await else {
                rec.last_checked_at = Some(now);
                dirty = true;
                continue;
            };

            let prev = rec.last_state_hash;
            rec.last_checked_at = Some(now);
            rec.last_state_hash = Some(state_hash);
            dirty = true;

            let changed = match prev {
                None => force, // baseline silently unless explicitly tested
                Some(old) => old != state_hash,
            };
            if changed {
                rec.last_fired_at = Some(now);
                rec.fire_count += 1;
                fired.push(TriggeredEvent {
                    trigger_id: rec.id.clone(),
                    trigger_name: rec.name.clone(),
                    summary,
                    prompt: rec.prompt.clone(),
                });
            }
        }

        if dirty {
            let _ = self.save(&list);
        }
        fired
    }
}

fn hash_str(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

async fn probe_trigger(
    kind: &TriggerKind,
    mcp: Option<&Arc<Mutex<McpManager>>>,
) -> Option<(u64, String)> {
    match kind {
        TriggerKind::FileWatch { path } => {
            let expanded = expand_tilde(path);
            let p = Path::new(&expanded);
            let fp = fingerprint_path(p)?;
            let h = hash_str(&fp);
            Some((h, format!("File change detected at `{path}` ({fp})")))
        }
        TriggerKind::CmdWatch { command } => {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.args(["-c", command]).kill_on_drop(true);
            let out = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                cmd.output(),
            )
            .await
            .ok()?
            .ok()?;
            let code = out.status.code().unwrap_or(-1);
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let combined = format!("exit={code}\n{stdout}\n{stderr}");
            let h = hash_str(&combined);
            let preview: String = combined.chars().take(600).collect();
            Some((h, format!("Command `{command}` changed:\n{preview}")))
        }
        TriggerKind::McpPoll {
            server,
            tool,
            arguments,
        } => {
            let mgr = mcp?;
            let guard = mgr.lock().await;
            let live_tools = guard.tools();
            let wanted = porcupine_tools::mcp_bridge::mcp_tool_name(server, tool);
            let target = live_tools
                .into_iter()
                .find(|t| t.definition().name == wanted)?;
            drop(guard);
            let ctx = porcupine_core::ToolContext::new(
                "trigger-poll",
                std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            );
            let args = if arguments.is_object() {
                arguments.clone()
            } else {
                serde_json::json!({})
            };
            let output = target.execute(args, &ctx).await.ok()?;
            let h = hash_str(&output.content);
            let preview: String = output.content.chars().take(800).collect();
            Some((
                h,
                format!("MCP `{server}/{tool}` update:\n{preview}"),
            ))
        }
    }
}

fn expand_tilde(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest).to_string_lossy().to_string();
        }
    }
    raw.to_string()
}

fn fingerprint_path(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.is_file() {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        return Some(format!("file size={} mtime={mtime}", meta.len()));
    }
    if meta.is_dir() {
        let mut entries: Vec<String> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(path) {
            for ent in rd.flatten().take(200) {
                if let Ok(m) = ent.metadata() {
                    let mtime = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    entries.push(format!(
                        "{}:{}:{}",
                        ent.file_name().to_string_lossy(),
                        m.len(),
                        mtime
                    ));
                }
            }
        }
        entries.sort();
        return Some(format!("dir entries={} hash={}", entries.len(), hash_str(&entries.join("|"))));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn file_watch_baselines_silently_then_fires_on_change() {
        let dir = tempfile::tempdir().unwrap();
        let watched = dir.path().join("notes.txt");
        std::fs::write(&watched, "v1").unwrap();

        let store = TriggerStore::new(dir.path());
        let rec = store
            .add(
                "watch-notes".to_string(),
                TriggerKind::FileWatch {
                    path: watched.display().to_string(),
                },
                10,
                "summarize changes".to_string(),
            )
            .unwrap();

        // First evaluation baselines silently.
        let first = store.evaluate_due(None, None, false).await;
        assert!(first.is_empty(), "baseline must not fire a false alert");

        // Modify file (different size -> guaranteed fingerprint change).
        std::fs::write(&watched, "v2 with more content").unwrap();
        let second = store.evaluate_due(None, Some(&rec.id), true).await;
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].trigger_name, "watch-notes");

        // Unchanged re-check stays silent.
        let third = store.evaluate_due(None, Some(&rec.id), true).await;
        assert!(third.is_empty());
    }
}
