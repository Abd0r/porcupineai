//! JARVIS-style proactive heartbeat engine tied to Discord (and any configured bridge).
//!
//! When enabled (`/proactive on`), the engine wakes on a configurable interval
//! (`proactivity.interval_mins`, default 15 min), reads `~/.porcupine-rs/HEARTBEAT.md`,
//! executes an isolated headless agent turn to carry out any standing instructions
//! from the user, and messages the configured Discord channel whenever there is
//! something real to report. If the agent replies `HEARTBEAT_OK` (or nothing),
//! it stays completely silent.

use crate::bridges::BridgeManager;
use chrono::Local;
use porcupine_agent::{AgentConfig, AgentDeps, AgentRuntime};
use porcupine_ai::{AiProvider, ProviderConfig};
use porcupine_auth::CredentialResolver;
use porcupine_core::{Config, InteractionMode, Model, PorcupineError, ProactivityConfig, Provider, Result};
use porcupine_sandbox::PolicyEngine;
use porcupine_tools::tasks::{TaskRecord, TaskRun, STATUS_OK};
use porcupine_tools::ToolRegistry;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Sentinel the model returns when there is nothing to act on or report.
pub const HEARTBEAT_OK: &str = "HEARTBEAT_OK";

/// Default wall-clock timeout for a single heartbeat tick.
const TICK_TIMEOUT: Duration = Duration::from_secs(180);

/// Starter content written to `~/.porcupine-rs/HEARTBEAT.md` when absent.
pub const HEARTBEAT_TEMPLATE: &str = "\
# Porcupine Heartbeat (JARVIS Standing Instructions)
#
# Write anything you want Porcupine to check, watch, or do automatically while
# `/proactive on` is active. Lines starting with `#` are ignored.
#
# Examples:
# - Check if any background experiment in ~/Project finished and summarize results.
# - Watch ~/porcupine-rs for uncommitted changes older than a day.
# - Every morning, give me a 3-bullet briefing on top AI/Rust news via web_search.
# - Remind me of upcoming deadlines listed in MEMORY.md.
";

/// Outcome of one proactive heartbeat tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TickOutcome {
    /// Sent a real message to the configured bridge channel.
    Sent(String),
    /// Agent returned `HEARTBEAT_OK` or empty text — no message sent.
    Silent,
    /// Same alert was already sent within `cooldown_mins`.
    Deduplicated,
    /// Heartbeat file had no active instructions (skipped without calling the LLM).
    EmptyChecklist,
    /// No destination channel configured (or bridge disabled).
    NoChannel(String),
}

/// Shared state for the proactive heartbeat engine.
pub struct ProactivityEngine {
    config: RwLock<Config>,
    model: RwLock<Model>,
    bridges: RwLock<Arc<BridgeManager>>,
    mcp: RwLock<Option<Arc<tokio::sync::Mutex<crate::McpManager>>>>,
    recent_hashes: Mutex<HashMap<u64, Instant>>,
    wake: Notify,
    stop: std::sync::atomic::AtomicBool,
    handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ProactivityEngine {
    /// Create a new engine (not yet spawned).
    pub fn new(config: Config, model: Model, bridges: Arc<BridgeManager>) -> Arc<Self> {
        Arc::new(Self {
            config: RwLock::new(config),
            model: RwLock::new(model),
            bridges: RwLock::new(bridges),
            mcp: RwLock::new(None),
            recent_hashes: Mutex::new(HashMap::new()),
            wake: Notify::new(),
            stop: std::sync::atomic::AtomicBool::new(false),
            handle: Mutex::new(None),
        })
    }

    /// Attach the live MCP manager so `mcp_poll` event triggers can query connected MCPs.
    pub fn set_mcp_manager(&self, mcp: Arc<tokio::sync::Mutex<crate::McpManager>>) {
        *self.mcp.write().unwrap_or_else(|e| e.into_inner()) = Some(mcp);
    }

    /// Create and spawn the background heartbeat loop.
    pub fn start(config: Config, model: Model, bridges: Arc<BridgeManager>) -> Arc<Self> {
        let engine = Self::new(config, model, bridges);
        engine.spawn_loop();
        engine
    }

    /// Path to the user's `HEARTBEAT.md` checklist.
    pub fn heartbeat_path(home_dir: &Path) -> PathBuf {
        home_dir.join("HEARTBEAT.md")
    }

    /// Ensure `HEARTBEAT.md` exists (creates starter template if missing).
    pub fn ensure_heartbeat_file(home_dir: &Path) -> PathBuf {
        let path = Self::heartbeat_path(home_dir);
        if !path.exists() {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&path, HEARTBEAT_TEMPLATE);
        }
        path
    }

    /// Update the live configuration (e.g. after `/proactive on|off|channel|interval`).
    pub fn update_config(&self, config: Config) {
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = config;
        self.wake.notify_one();
    }

    /// Update the live model (e.g. after `/model`).
    pub fn update_model(&self, model: Model) {
        *self.model.write().unwrap_or_else(|e| e.into_inner()) = model;
    }

    /// Swap the live bridge manager (e.g. after changing Discord channel/token).
    pub fn update_bridges(&self, bridges: Arc<BridgeManager>) {
        *self.bridges.write().unwrap_or_else(|e| e.into_inner()) = bridges;
    }

    /// Current bridge manager snapshot.
    pub fn bridges(&self) -> Arc<BridgeManager> {
        self.bridges.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Current proactivity config snapshot.
    pub fn proactivity_config(&self) -> ProactivityConfig {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .proactivity
            .clone()
    }

    /// Resolve the active destination channel (`proactivity.channel_id` or Discord default).
    pub fn resolved_channel(&self) -> Option<String> {
        let cfg = self.proactivity_config();
        if let Some(ch) = cfg.channel_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(ch.to_string());
        }
        let bridges = self.bridges.read().unwrap_or_else(|e| e.into_inner()).clone();
        if cfg.bridge.eq_ignore_ascii_case("discord") {
            return bridges.discord().default_channel();
        }
        None
    }

    /// Concise one-line status string for `/proactive status`.
    pub fn status_line(&self) -> String {
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner()).clone();
        let p = &cfg.proactivity;
        let state = if p.enabled { "ON" } else { "OFF" };
        let ch = self
            .resolved_channel()
            .unwrap_or_else(|| "unset (run /proactive channel <id>)".to_string());
        let bridges = self.bridges.read().unwrap_or_else(|e| e.into_inner()).clone();
        let bridge_ok = bridges.enabled()
            && bridges
                .get(&p.bridge)
                .map(|b| b.is_configured())
                .unwrap_or(false);
        format!(
            "proactive={state} · interval={}m · bridge={} ({}) · channel={ch} · tasks={} · file={}",
            p.interval_mins.max(1),
            p.bridge,
            if bridge_ok { "ready" } else { "not configured" },
            if p.deliver_tasks { "on" } else { "off" },
            Self::heartbeat_path(&cfg.home_dir).display()
        )
    }

    fn spawn_loop(self: &Arc<Self>) {
        let engine = Arc::clone(self);
        let jh = tokio::spawn(async move {
            loop {
                if engine.stop.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let p = engine.proactivity_config();
                if !p.enabled {
                    engine.wake.notified().await;
                    continue;
                }
                let wait = Duration::from_secs(p.interval_mins.max(1) * 60);
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {
                        if !engine.proactivity_config().enabled
                            || engine.stop.load(std::sync::atomic::Ordering::Relaxed)
                        {
                            continue;
                        }
                        match engine.run_tick(false).await {
                            Ok(TickOutcome::Sent(_)) => {
                                tracing::info!(target = "porcupine::proactivity", "delivered proactive update");
                            }
                            Ok(other) => {
                                tracing::debug!(target = "porcupine::proactivity", outcome = ?other, "heartbeat tick complete");
                            }
                            Err(err) => {
                                tracing::warn!(target = "porcupine::proactivity", error = %err, "heartbeat tick failed");
                            }
                        }
                    }
                    _ = engine.wake.notified() => {
                        // Config changed or shutdown requested; re-evaluate loop immediately.
                    }
                }
            }
        });
        *self.handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(jh);
    }

    /// Run one heartbeat tick immediately (e.g. `/proactive now`). Bypasses
    /// the duplicate cooldown so manual triggers always report fresh output.
    pub async fn trigger_now(&self) -> Result<TickOutcome> {
        self.run_tick(true).await
    }

    async fn run_tick(&self, force: bool) -> Result<TickOutcome> {
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner()).clone();
        let model = self.model.read().unwrap_or_else(|e| e.into_inner()).clone();
        let bridges = self.bridges.read().unwrap_or_else(|e| e.into_inner()).clone();
        let mcp = self.mcp.read().unwrap_or_else(|e| e.into_inner()).clone();
        let p = &cfg.proactivity;

        // 1. Evaluate zero-cost event triggers (file_watch, cmd_watch, mcp_poll).
        let trigger_store = crate::triggers::TriggerStore::new(&cfg.home_dir);
        let fired = trigger_store.evaluate_due(mcp.as_ref(), None, force).await;
        if !fired.is_empty() {
            let mut body = String::new();
            for ev in &fired {
                body.push_str(&format!("**Trigger `{}`**: {}\n", ev.trigger_name, ev.summary));
                if !ev.prompt.is_empty() {
                    body.push_str(&format!("_Note: {}_\n", ev.prompt));
                }
            }
            if cfg!(target_os = "macos") {
                let first_title = format!("Porcupine Trigger: {}", fired[0].trigger_name);
                let first_msg: String = fired[0]
                    .summary
                    .chars()
                    .take(180)
                    .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
                    .collect();
                let _ = std::process::Command::new("osascript")
                    .args([
                        "-e",
                        "on run argv",
                        "-e",
                        "display notification (item 1 of argv) with title (item 2 of argv)",
                        "-e",
                        "end run",
                        "--",
                        &first_msg,
                        &first_title,
                    ])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
            if let Some(ch) = self.resolved_channel() {
                let _ = bridges.send(&p.bridge, &ch, &body).await;
            }
        }

        let hb_path = Self::ensure_heartbeat_file(&cfg.home_dir);
        let raw_hb = std::fs::read_to_string(&hb_path).unwrap_or_default();
        let instructions = active_heartbeat_lines(&raw_hb);
        if instructions.is_empty() && !force {
            return Ok(TickOutcome::EmptyChecklist);
        }

        let Some(channel_id) = self.resolved_channel() else {
            return Ok(TickOutcome::NoChannel(
                "no Discord channel configured — run `/proactive channel <id>`".to_string(),
            ));
        };
        if !bridges.enabled() {
            return Ok(TickOutcome::NoChannel(
                "bridges are disabled — set `bridges.enabled = true` in settings.json".to_string(),
            ));
        }

        let memory_path = {
            let p1 = cfg.home_dir.join("memory").join("MEMORY.md");
            if p1.is_file() {
                p1
            } else {
                cfg.home_dir.join("MEMORY.md")
            }
        };
        let memory_snippet = std::fs::read_to_string(&memory_path)
            .ok()
            .map(|s| s.chars().take(6000).collect::<String>())
            .filter(|s| !s.trim().is_empty());

        let now_str = Local::now().format("%Y-%m-%d %H:%M %Z").to_string();
        let mut prompt = format!(
            "You are Porcupine running in proactive JARVIS mode.\n\
             Current local time: {now_str}\n\n\
             Execute the user's standing instructions below. Use tools when needed to actually check \
             or do what was asked — do not guess or fabricate.\n\
             - If there is something actionable, noteworthy, or requested to report right now, \
             reply with a crisp, direct message addressed to the user (it will be sent straight to Discord).\n\
             - If nothing needs the user's attention right now, reply with EXACTLY `{HEARTBEAT_OK}` \
             and nothing else (so we stay completely silent).\n\n\
             ## Standing Instructions (HEARTBEAT.md)\n"
        );
        if instructions.is_empty() {
            prompt.push_str("(HEARTBEAT.md has no active lines yet; briefly confirm JARVIS heartbeat is connected and working, or return HEARTBEAT_OK.)\n");
        } else {
            prompt.push_str(&instructions);
            prompt.push('\n');
        }
        if let Some(mem) = memory_snippet {
            prompt.push_str("\n## Memory (MEMORY.md)\n");
            prompt.push_str(&mem);
            prompt.push('\n');
        }

        let reply = self.execute_headless(&cfg, &model, &bridges, &prompt).await?;
        let trimmed = reply.trim();
        if trimmed.is_empty() || trimmed == HEARTBEAT_OK {
            return Ok(TickOutcome::Silent);
        }

        if !force && p.cooldown_mins > 0 && self.is_duplicate(trimmed, p.cooldown_mins) {
            return Ok(TickOutcome::Deduplicated);
        }

        bridges.send(&p.bridge, &channel_id, trimmed).await?;
        self.record_sent(trimmed);
        Ok(TickOutcome::Sent(trimmed.to_string()))
    }

    async fn execute_headless(
        &self,
        cfg: &Config,
        model: &Model,
        bridges: &Arc<BridgeManager>,
        prompt: &str,
    ) -> Result<String> {
        let api_key = CredentialResolver::new(&cfg.home_dir)
            .resolve(model.provider.as_str())
            .await
            .map(|c| c.value);
        let provider: Arc<dyn Provider> = Arc::new(AiProvider::new(ProviderConfig {
            api_key,
            base_url_override: cfg.base_url.clone(),
            runtime_session_id: None,
            timeout_secs: cfg.request_timeout_secs,
            max_retries: cfg.max_retries,
            user_agent: Some(format!("porcupine-rs/{}", env!("CARGO_PKG_VERSION"))),
        }));
        let mode = match cfg.mode {
            InteractionMode::Ask => InteractionMode::Normal,
            other => other,
        };
        let mut registry = ToolRegistry::core();
        for tool in bridges.tools() {
            registry.register(tool);
        }
        let session_id = format!("heartbeat-{}", uuid::Uuid::new_v4());
        let agent_cfg = AgentConfig {
            session_id: session_id.clone(),
            model: model.clone(),
            cwd: cfg.cwd.clone(),
            system_prompt: cfg.system_prompt.clone(),
            max_tokens: cfg.max_tokens,
            temperature: cfg.temperature,
            thinking_level: cfg.thinking_level,
            mode,
            max_steps: cfg.max_agent_steps,
            max_subagent_concurrency: cfg.subagent_concurrency,
            auto_compact_threshold: cfg.auto_compact_threshold,
            no_session: true,
            session_title: Some("proactive heartbeat".to_string()),
        };
        let runtime = AgentRuntime::new(
            agent_cfg,
            AgentDeps {
                provider,
                store: None,
                registry,
                policy: Arc::new(PolicyEngine::new(mode)),
                approval: None,
                sandbox: cfg.sandbox,
            },
        )?;
        runtime.reload_resources(cfg);
        runtime.configure_subagent_storage(&cfg.home_dir, &session_id);

        match tokio::time::timeout(TICK_TIMEOUT, runtime.run_turn(prompt)).await {
            Ok(Ok(outcome)) => Ok(outcome.text),
            Ok(Err(e)) => Err(e),
            Err(_) => {
                runtime.cancel();
                Err(PorcupineError::Other(format!(
                    "heartbeat timed out after {}s",
                    TICK_TIMEOUT.as_secs()
                )))
            }
        }
    }

    fn hash_alert(text: &str) -> u64 {
        let normalized = text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in normalized.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h
    }

    fn is_duplicate(&self, text: &str, cooldown_mins: u64) -> bool {
        let hash = Self::hash_alert(text);
        let ttl = Duration::from_secs(cooldown_mins * 60);
        let now = Instant::now();
        let mut map = self.recent_hashes.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, ts| now.duration_since(*ts) < ttl);
        map.contains_key(&hash)
    }

    fn record_sent(&self, text: &str) {
        let hash = Self::hash_alert(text);
        let mut map = self.recent_hashes.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 256 {
            map.clear();
        }
        map.insert(hash, Instant::now());
    }

    /// Stop the background heartbeat loop cleanly.
    pub fn shutdown(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.wake.notify_waiters();
        if let Some(jh) = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
            jh.abort();
        }
    }
}

/// Strip blank lines and `#` comment lines from `HEARTBEAT.md`.
pub fn active_heartbeat_lines(raw: &str) -> String {
    raw.lines()
        .filter(|line| {
            let t = line.trim();
            !t.is_empty() && !t.starts_with('#')
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Format a completed scheduled task (`/cron`, `/remind`, `/task`) for Discord.
pub fn format_task_delivery(task: &TaskRecord, run: &TaskRun) -> String {
    let icon = if run.status == STATUS_OK { "◈" } else { "✗" };
    let body = run
        .output
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(no output)");
    if body == HEARTBEAT_OK {
        return String::new();
    }
    format!("**{icon} {}**\n{body}", task.title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_has_no_active_lines() {
        assert!(active_heartbeat_lines(HEARTBEAT_TEMPLATE).is_empty());
    }

    #[test]
    fn active_lines_keep_real_instructions() {
        let raw = "# header\n\n- Check repo status\n  # comment\n- Ping me at 9am\n";
        assert_eq!(
            active_heartbeat_lines(raw),
            "- Check repo status\n- Ping me at 9am"
        );
    }

    #[test]
    fn dedup_ignores_whitespace_and_case() {
        let engine = ProactivityEngine::new(
            Config::default(),
            serde_json::from_value(serde_json::json!({
                "id": "m", "name": "M", "provider": "openai", "api": "openai-completions",
                "baseUrl": "https://api.openai.com/v1", "reasoning": false, "input": ["text"],
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                "contextWindow": 8192, "maxTokens": 1024
            }))
            .unwrap(),
            Arc::new(BridgeManager::from_config(&Default::default())),
        );
        assert!(!engine.is_duplicate("Build finished!", 60));
        engine.record_sent("Build finished!");
        assert!(engine.is_duplicate("  build   FINISHED! ", 60));
        assert!(!engine.is_duplicate("Different alert", 60));
    }
}
