//! Subagent worker pool: the `subagent` tool and its bounded runtime manager.
//!
//! A subagent is a real [`AgentRuntime`] with a fresh transcript, its own tool
//! registry, no session store, and a smaller step budget. It shares the
//! parent's provider, workspace, model, approval callback and policy, and every
//! request it makes carries the PARENT session id so provider-side attribution
//! (OpenCode Go session routing) stays attached to the live session.
//!
//! Concurrency is bounded by a semaphore sized from
//! `AgentConfig::max_subagent_concurrency`. Live status is broadcast on
//! `subagent_events()` and as `AgentEvent::SubagentUpdated` /
//! `AgentEvent::SubagentsUpdated`.

use crate::config::{AgentConfig, AgentDeps};
use crate::profiles;
use crate::runtime::{AgentRuntime, RuntimeState};
use parking_lot::{Mutex, RwLock};
use porcupine_core::{
    AgentEvent, AgentProfile, ApprovalCallback, AskQuestionCallback, AskQuestionRequest,
    CompletionRequest, Message, PorcupineError, Provider, Result, Role, StreamEvent,
    SubagentRunInfo, SubagentStatus, ThinkingLevel, ToolContext, ToolDefinition, ToolOutput,
    ToolRisk, ToolTrait,
};
use porcupine_sandbox::PolicyEngine;
#[cfg(test)]
use porcupine_tools::ToolRegistry;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

/// Maximum nesting depth for subagents. Depth 0 is the main agent; a child at
/// depth 2 (`MAX_SUBAGENT_DEPTH`) may no longer spawn children.
pub const MAX_SUBAGENT_DEPTH: usize = 2;
/// Step budget for a child run (smaller than the parent's).
/// Default per-subagent step cap (`0` = unlimited, matching Main Agent).
pub const SUBAGENT_MAX_STEPS: usize = 0;
/// Number of runs retained in `subagents()` snapshots.
pub const MAX_RETAINED_RUNS: usize = 32;
/// Preview length for `SubagentRunInfo.result_preview`.
pub const RESULT_PREVIEW_CHARS: usize = 300;
/// Maximum characters of the child's final output kept in a persisted
/// [`SubagentRecord`]; longer transcripts are truncated with `…`.
pub const RECORD_OUTPUT_CHARS: usize = 16_000;
/// Maximum characters of the child's task prompt kept in a persisted record.
pub const RECORD_PROMPT_CHARS: usize = 4_000;

/// Directory (under the state home `$PORCUPINE_RS_HOME`) holding one JSON file
/// per finished subagent run, grouped by parent session:
/// `<home>/subagents/<parent_session_id>/<run-id>.json`.
pub fn subagent_records_dir(home_dir: &Path) -> PathBuf {
    home_dir.join("subagents")
}

/// Durable record of one subagent run, written when the run reaches a terminal
/// status and read back by [`SubagentShared::recall`].
///
/// `tag` is the run's `SubagentRunInfo::name` (the `name` argument the parent
/// passed to the `subagent` tool, e.g. `tests`); `recall("@tests")` matches it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentRecord {
    /// Run id (UUID).
    pub id: String,
    /// Short tag/name of the worker (`@tag` lookup).
    #[serde(default)]
    pub tag: String,
    /// The task prompt the parent gave the worker (truncated).
    #[serde(default)]
    pub prompt: String,
    pub status: SubagentStatus,
    /// The child's final output text (truncated to [`RECORD_OUTPUT_CHARS`]).
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub iterations: u32,
    #[serde(default)]
    pub last_tool: Option<String>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default = "chrono::Utc::now")]
    pub created_at: chrono::DateTime<chrono::Utc>,
    #[serde(default)]
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Where finished runs are persisted. Configured once at runtime startup via
/// [`SubagentShared::configure_persistence`]; `None` disables persistence.
#[derive(Debug, Clone)]
struct PersistenceConfig {
    home_dir: PathBuf,
    parent_session_id: String,
}

impl SubagentRecord {
    /// `true` when this record has reached a terminal status.
    pub fn is_terminal(&self) -> bool {
        self.status.is_terminal()
    }

    /// `true` when `needle` matches this record's id (exact or unique prefix)
    /// or its tag (`@tag`, `tag`, or the `agent-<n>` default name).
    pub fn matches(&self, needle: &str) -> bool {
        id_matches(&self.id, needle) || tag_matches(&self.tag, needle)
    }
}

/// Exact id match or an unambiguous-enough prefix match (>= 3 chars).
fn id_matches(id: &str, needle: &str) -> bool {
    if id == needle {
        return true;
    }
    needle.len() >= 3 && id.starts_with(needle)
}

/// Tag match: `@tag`, `tag` or `#tag`, case-insensitive.
fn tag_matches(tag: &str, needle: &str) -> bool {
    let needle = needle.trim();
    if needle.is_empty() || tag.is_empty() {
        return false;
    }
    let bare = needle.trim_start_matches(['@', '#']);
    bare.eq_ignore_ascii_case(tag) || needle.eq_ignore_ascii_case(tag)
}

/// Curated pool of 12 memorable auto-assigned subagent names.
pub const SUBAGENT_NAME_POOL: [&str; 12] = [
    "atlas", "nova", "quill", "scout", "spark", "buck",
    "tinker", "orion", "lyra", "vega", "cipher", "echo",
];

/// Pick an automatic friendly name from [`SUBAGENT_NAME_POOL`] for 1-based `seq`.
pub fn auto_subagent_name(seq: u64) -> String {
    let idx = seq.saturating_sub(1) as usize;
    let base = SUBAGENT_NAME_POOL[idx % SUBAGENT_NAME_POOL.len()];
    let round = idx / SUBAGENT_NAME_POOL.len();
    if round == 0 {
        base.to_string()
    } else {
        format!("{base}-{}", round + 1)
    }
}

/// Shared subagent bookkeeping: live runs, retention order, concurrency gate.
pub struct SubagentShared {
    state: Arc<RuntimeState>,
    permits: RwLock<Arc<Semaphore>>,
    concurrency: std::sync::atomic::AtomicUsize,
    runs: Mutex<VecDeque<SubagentRunInfo>>,
    active: Mutex<Vec<(String, CancellationToken)>>,
    seq: AtomicU64,
    /// Optional persistence target for finished runs (set by the runtime).
    persistence: Mutex<Option<PersistenceConfig>>,
    /// Full child outputs of finished runs, keyed by run id, so a persisted
    /// record carries the whole final message instead of a 300-char preview.
    outputs: Mutex<Vec<(String, String)>>,
    /// Named profiles (`@explore`, `@architect`, ...) a child may be scoped to.
    /// Populated by the runtime from `Config::profiles` (with the built-ins
    /// merged in); while empty, the `subagent` tool's `profile` argument
    /// resolves to nothing and every child inherits the parent's tool set.
    profiles: RwLock<Vec<AgentProfile>>,
    /// Per-subagent fallback inbox for messages sent before a child's runtime
    /// finishes booting; drained directly into the child's `steer` queue.
    mailbox: Mutex<std::collections::HashMap<String, VecDeque<(String, String)>>>,
    /// Live `RuntimeState` handles of currently running subagents, keyed by
    /// lowercase run id and lowercase `@name` for direct `steer` injection.
    live_states: Mutex<std::collections::HashMap<String, Arc<RuntimeState>>>,
}

impl SubagentShared {
    pub(crate) fn new(state: Arc<RuntimeState>, concurrency: usize) -> Self {
        let concurrency = concurrency.max(1);
        Self {
            state,
            permits: RwLock::new(Arc::new(Semaphore::new(concurrency))),
            concurrency: std::sync::atomic::AtomicUsize::new(concurrency),
            runs: Mutex::new(VecDeque::new()),
            active: Mutex::new(Vec::new()),
            seq: AtomicU64::new(0),
            persistence: Mutex::new(None),
            outputs: Mutex::new(Vec::new()),
            profiles: RwLock::new(Vec::new()),
            mailbox: Mutex::new(std::collections::HashMap::new()),
            live_states: Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Register a running child's `RuntimeState` so peer/parent messages inject
    /// directly into its live `steer` queue.
    pub(crate) fn register_live_state(&self, id: &str, name: &str, child_state: Arc<RuntimeState>) {
        let mut live = self.live_states.lock();
        live.insert(id.to_ascii_lowercase(), child_state.clone());
        let name_key = name.trim().trim_start_matches('@').to_ascii_lowercase();
        if !name_key.is_empty() {
            live.insert(name_key, child_state.clone());
        }
        drop(live);
        // Drain any pre-arrival mailbox entries straight into the child's steer queue.
        let pending = self.drain_messages(id, name);
        if !pending.is_empty() {
            let mut steer = child_state.steer.lock();
            for (from, body) in pending {
                steer.push_back(format!("[steer from @{from}]: {body}"));
            }
        }
    }

    /// Unregister a child's `RuntimeState` when it finishes.
    pub(crate) fn unregister_live_state(&self, id: &str, name: &str) {
        let mut live = self.live_states.lock();
        live.remove(&id.to_ascii_lowercase());
        let name_key = name.trim().trim_start_matches('@').to_ascii_lowercase();
        if !name_key.is_empty() {
            live.remove(&name_key);
        }
    }

    /// Deliver a message directly as live `steer` to the Main Agent (`@parent` /
    /// `@main`) or any currently running subagent (`id` or `@name`). Falls back
    /// to the startup mailbox if the target is still booting.
    pub fn post_message(&self, target: &str, from: &str, body: &str) -> &'static str {
        let key = target.trim().trim_start_matches('@').to_ascii_lowercase();
        if key.is_empty() {
            return "ignored empty target";
        }
        let formatted = format!("[steer from @{from}]: {body}");
        if key == "parent" || key == "main" {
            self.state.steer.lock().push_back(formatted);
            return "injected as live steer into main agent";
        }
        if let Some(child_state) = self.live_states.lock().get(&key).cloned() {
            child_state.steer.lock().push_back(formatted);
            return "injected as live steer into running subagent";
        }
        let mut bus = self.mailbox.lock();
        let q = bus.entry(key).or_default();
        if q.len() >= 32 {
            q.pop_front();
        }
        q.push_back((from.to_string(), body.to_string()));
        "queued for steer injection on subagent startup"
    }

    /// Drain all pending peer/parent messages addressed to `id` or `name`.
    pub fn drain_messages(&self, id: &str, name: &str) -> Vec<(String, String)> {
        let mut bus = self.mailbox.lock();
        let mut out = Vec::new();
        for raw in [id, name] {
            let key = raw.trim().trim_start_matches('@').to_ascii_lowercase();
            if let Some(mut q) = bus.remove(&key) {
                out.extend(q.drain(..));
            }
        }
        out
    }

    /// Cancel a running subagent by its `id` or `@name`. Returns `true` if found.
    pub fn stop_run(&self, target: &str) -> bool {
        let needle = target.trim().trim_start_matches('@');
        if needle.is_empty() {
            return false;
        }
        // Resolve matching run id from recent runs if `needle` is a name.
        let resolved_id = self
            .runs
            .lock()
            .iter()
            .find(|r| r.id == needle || r.name.eq_ignore_ascii_case(needle))
            .map(|r| r.id.clone())
            .unwrap_or_else(|| needle.to_string());
        let active = self.active.lock();
        if let Some((_, tok)) = active.iter().find(|(id, _)| *id == resolved_id) {
            tok.cancel();
            true
        } else {
            false
        }
    }

    /// Replace the named profiles available to `subagent` children.
    ///
    /// Called by the runtime once per configuration change with
    /// `profiles::all_profiles(&cfg)` (built-ins plus user overrides).
    pub fn set_profiles(&self, profiles: Vec<AgentProfile>) {
        *self.profiles.write() = profiles;
    }

    /// Named profiles currently available to `subagent` children.
    pub fn profiles(&self) -> Vec<AgentProfile> {
        self.profiles.read().clone()
    }

    /// Resolve a profile name, tolerating a leading `@` and case differences.
    pub fn profile(&self, name: &str) -> Option<AgentProfile> {
        let needle = name.trim().trim_start_matches('@').trim();
        if needle.is_empty() {
            return None;
        }
        self.profiles
            .read()
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(needle))
            .cloned()
    }

    /// Names of every profile currently available (for error messages).
    pub fn profile_names(&self) -> Vec<String> {
        self.profiles
            .read()
            .iter()
            .map(|p| p.name.clone())
            .collect()
    }

    /// Enable persistence of finished runs under
    /// `<home_dir>/subagents/<parent_session_id>/<run-id>.json`.
    ///
    /// Call once after construction (the runtime does this from
    /// `AgentRuntime::new` using the parent session id and `home_dir`); it is
    /// idempotent and safe to call again after a session switch. Runs that
    /// finish before it is called are simply not persisted.
    pub fn configure_persistence(&self, home_dir: PathBuf, parent_session_id: String) {
        *self.persistence.lock() = Some(PersistenceConfig {
            home_dir,
            parent_session_id,
        });
    }

    /// Disable persistence (finished runs stay in memory only).
    pub fn clear_persistence(&self) {
        *self.persistence.lock() = None;
    }

    /// Directory finished runs of the configured parent session are written to,
    /// or `None` when persistence is disabled.
    pub fn records_dir(&self) -> Option<PathBuf> {
        self.persistence.lock().as_ref().map(|cfg| {
            subagent_records_dir(&cfg.home_dir).join(sanitize_component(&cfg.parent_session_id))
        })
    }

    /// Remember the full output text of a finished run (bounded).
    fn remember_output(&self, id: &str, output: &str) {
        let mut outputs = self.outputs.lock();
        if let Some(slot) = outputs.iter_mut().find(|(rid, _)| rid == id) {
            slot.1 = output.to_string();
        } else {
            outputs.push((id.to_string(), output.to_string()));
            while outputs.len() > MAX_RETAINED_RUNS {
                outputs.remove(0);
            }
        }
    }

    fn output_of(&self, id: &str) -> Option<String> {
        self.outputs
            .lock()
            .iter()
            .find(|(rid, _)| rid == id)
            .map(|(_, text)| text.clone())
    }

    /// Persist a terminal run record. Best effort: a persistence failure is
    /// logged and never fails the run.
    fn persist_record(&self, info: &SubagentRunInfo) {
        let Some(cfg) = self.persistence.lock().clone() else {
            return;
        };
        if !info.status.is_terminal() {
            return;
        }
        let output = self
            .output_of(&info.id)
            .or_else(|| info.result_preview.clone())
            .unwrap_or_default();
        let record = SubagentRecord {
            id: info.id.clone(),
            tag: info.name.clone(),
            prompt: truncate_chars(&info.task, RECORD_PROMPT_CHARS),
            status: info.status,
            output: truncate_chars(&output, RECORD_OUTPUT_CHARS),
            error: info.error.clone(),
            iterations: info.steps,
            last_tool: info.last_tool.clone(),
            parent_session_id: info
                .parent_session_id
                .clone()
                .or_else(|| Some(cfg.parent_session_id.clone())),
            created_at: info.started_at,
            finished_at: info.finished_at.or_else(|| Some(chrono::Utc::now())),
        };
        let dir =
            subagent_records_dir(&cfg.home_dir).join(sanitize_component(&cfg.parent_session_id));
        if let Err(e) = write_record(&dir, &record) {
            tracing::warn!(run = %record.id, error = %e, "failed to persist subagent record");
        }
    }

    /// Look up a finished or active run by exact id, id prefix, `@tag` or tag.
    ///
    /// Active/retained in-memory runs are checked first; when nothing matches
    /// the persisted records of the configured parent session directory are
    /// scanned (newest `finished_at` first). Returns `None` when unknown.
    pub fn recall(&self, id_or_tag: &str) -> Option<SubagentRecord> {
        let needle = id_or_tag.trim();
        if needle.is_empty() {
            return None;
        }
        // 1. Live/retained snapshot (queued or running runs have no file yet).
        let from_run = {
            let runs = self.runs.lock();
            runs.iter()
                .find(|r| id_matches(&r.id, needle) || tag_matches(&r.name, needle))
                .map(|r| {
                    let output = self
                        .output_of(&r.id)
                        .or_else(|| r.result_preview.clone())
                        .unwrap_or_default();
                    SubagentRecord {
                        id: r.id.clone(),
                        tag: r.name.clone(),
                        prompt: truncate_chars(&r.task, RECORD_PROMPT_CHARS),
                        status: r.status,
                        output: truncate_chars(&output, RECORD_OUTPUT_CHARS),
                        error: r.error.clone(),
                        iterations: r.steps,
                        last_tool: r.last_tool.clone(),
                        parent_session_id: r.parent_session_id.clone(),
                        created_at: r.started_at,
                        finished_at: r.finished_at,
                    }
                })
        };
        if from_run.is_some() {
            return from_run;
        }
        // 2. Persisted records of the current parent session.
        let dir = self.records_dir()?;
        let mut matches = read_records_in(&dir)
            .into_iter()
            .filter(|r| r.matches(needle))
            .collect::<Vec<_>>();
        matches.sort_by(|a, b| {
            b.finished_at
                .cmp(&a.finished_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        matches.into_iter().next()
    }

    /// Cancel the active run matching `id_or_tag` (exact id, id prefix, `@tag`
    /// or tag). Returns `false` when no active run matched (unknown id, or the
    /// run already finished).
    pub fn kill(&self, id_or_tag: &str) -> bool {
        let needle = id_or_tag.trim();
        if needle.is_empty() {
            return false;
        }
        let tokens: Vec<CancellationToken> = {
            let active = self.active.lock();
            active
                .iter()
                .filter(|(id, _)| {
                    if id_matches(id, needle) {
                        return true;
                    }
                    // Tags live on the run record, not the active entry.
                    self.runs
                        .lock()
                        .iter()
                        .any(|r| &r.id == id && tag_matches(&r.name, needle))
                })
                .map(|(_, token)| token.clone())
                .collect()
        };
        if tokens.is_empty() {
            return false;
        }
        for token in &tokens {
            token.cancel();
        }
        true
    }

    /// Every persisted record for the configured parent session (newest
    /// first). Empty when persistence is disabled or nothing was written.
    pub fn records(&self) -> Vec<SubagentRecord> {
        let Some(dir) = self.records_dir() else {
            return Vec::new();
        };
        let mut records = read_records_in(&dir);
        records.sort_by(|a, b| {
            b.finished_at
                .cmp(&a.finished_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        records
    }

    /// Bounded concurrency of the pool (`max_subagent_concurrency`).
    pub fn concurrency(&self) -> usize {
        self.concurrency.load(Ordering::Relaxed)
    }

    /// Update the subagent concurrency limit live (from `/settings`).
    pub fn set_concurrency(&self, limit: usize) {
        let clamped = limit.clamp(1, 32);
        self.concurrency.store(clamped, Ordering::Relaxed);
        *self.permits.write() = Arc::new(Semaphore::new(clamped));
    }

    /// Snapshot of retained runs (at most [`MAX_RETAINED_RUNS`]), oldest first.
    pub fn snapshot(&self) -> Vec<SubagentRunInfo> {
        self.runs.lock().iter().cloned().collect()
    }

    /// Active (queued or running) runs.
    pub fn active_runs(&self) -> Vec<SubagentRunInfo> {
        self.runs
            .lock()
            .iter()
            .filter(|r| r.status.is_active())
            .cloned()
            .collect()
    }

    /// Next sequential worker number, used for the default `agent-<n>` name.
    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Insert or update a run, then broadcast it plus the full snapshot.
    fn publish(&self, info: SubagentRunInfo) {
        let snapshot = {
            let mut runs = self.runs.lock();
            if let Some(existing) = runs.iter_mut().find(|r| r.id == info.id) {
                *existing = info.clone();
            } else {
                runs.push_back(info.clone());
            }
            // Evict the oldest terminal runs beyond the retention window.
            while runs.len() > MAX_RETAINED_RUNS {
                let evictable = runs
                    .iter()
                    .position(|r| r.status.is_terminal() && r.id != info.id);
                match evictable {
                    Some(idx) => {
                        runs.remove(idx);
                    }
                    None => break,
                }
            }
            runs.iter().cloned().collect::<Vec<_>>()
        };
        if info.status.is_terminal() {
            self.persist_record(&info);
        }
        let _ = self.state.subagent_events.send(info.clone());
        self.state.emit(AgentEvent::SubagentUpdated { run: info });
        self.state
            .emit(AgentEvent::SubagentsUpdated { runs: snapshot });
    }

    fn register_active(&self, id: &str, token: CancellationToken) {
        self.active.lock().push((id.to_string(), token));
    }

    fn unregister_active(&self, id: &str) {
        self.active.lock().retain(|(rid, _)| rid != id);
    }

    /// Cancel every active child run (called by `AgentRuntime::cancel`).
    pub(crate) fn cancel_all(&self) {
        let tokens: Vec<CancellationToken> = self
            .active
            .lock()
            .iter()
            .map(|(_, tok)| tok.clone())
            .collect();
        for token in tokens {
            token.cancel();
        }
    }
}

/// File-system-safe component for a session id (ids are UUIDs in practice,
/// but a user-supplied `--session` may contain path separators).
fn sanitize_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.').to_string();
    if trimmed.is_empty() {
        "session".to_string()
    } else {
        trimmed
    }
}

/// Write one record as `<dir>/<run-id>.json` via a temp file + rename.
fn write_record(dir: &Path, record: &SubagentRecord) -> Result<()> {
    std::fs::create_dir_all(dir)
        .map_err(|e| PorcupineError::Io(format!("create dir {}: {e}", dir.display())))?;
    let path = dir.join(format!("{}.json", sanitize_component(&record.id)));
    let tmp = dir.join(format!("{}.json.tmp", sanitize_component(&record.id)));
    let json = serde_json::to_string_pretty(record)?;
    std::fs::write(&tmp, json)
        .map_err(|e| PorcupineError::Io(format!("write {}: {e}", tmp.display())))?;
    std::fs::rename(&tmp, &path)
        .map_err(|e| PorcupineError::Io(format!("rename {}: {e}", path.display())))?;
    Ok(())
}

/// Read every `*.json` record in `dir`, skipping unreadable/malformed files.
fn read_records_in(dir: &Path) -> Vec<SubagentRecord> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Ok(record) = serde_json::from_str::<SubagentRecord>(&text) {
            out.push(record);
        }
    }
    out
}

/// Apply a child event to a run record. Returns true when the record changed
/// and should be re-published.
fn apply_child_event(run: &mut SubagentRunInfo, event: &AgentEvent) -> bool {
    match event {
        AgentEvent::TurnStarted { .. } => {
            run.status = SubagentStatus::Running;
            run.phase = "thinking".to_string();
            true
        }
        AgentEvent::Stream(_) => {
            if run.phase != "thinking" {
                run.phase = "thinking".to_string();
                return true;
            }
            false
        }
        AgentEvent::ToolStarted { name, .. } => {
            run.phase = format!("tool:{name}");
            run.last_tool = Some(name.clone());
            true
        }
        AgentEvent::ToolFinished { name, .. } => {
            run.phase = "thinking".to_string();
            run.last_tool = Some(name.clone());
            true
        }
        AgentEvent::Message { message } => {
            if message.role == porcupine_core::Role::Assistant {
                run.steps += 1;
                run.phase = "thinking".to_string();
                return true;
            }
            false
        }
        AgentEvent::Compaction { .. } => {
            run.phase = "compacting".to_string();
            true
        }
        AgentEvent::TurnFinished { .. } => {
            run.phase = "finalizing".to_string();
            true
        }
        _ => false,
    }
}

/// Provider wrapper that pins every child request to the parent session id.
struct PinnedProvider {
    inner: Arc<dyn Provider>,
    session_id: String,
}

#[async_trait::async_trait]
impl Provider for PinnedProvider {
    async fn stream(&self, mut request: CompletionRequest) -> Result<mpsc::Receiver<StreamEvent>> {
        request.session_id = Some(self.session_id.clone());
        self.inner.stream(request).await
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn supports_model(&self, model: &porcupine_core::Model) -> bool {
        self.inner.supports_model(model)
    }
}

/// The `subagent` tool exposed to the model.
pub struct SubagentTool {
    inner: Arc<SubagentHandle>,
}

/// Shared handle to the pool plus the depth at which the tool is installed.
struct SubagentHandle {
    shared: Arc<SubagentShared>,
    state: Arc<RuntimeState>,
    depth: usize,
}

impl SubagentTool {
    /// Root tool (depth 0) bound to a runtime.
    pub fn new(runtime: Arc<AgentRuntime>) -> Self {
        Self {
            inner: Arc::new(SubagentHandle {
                shared: runtime.subagents.clone(),
                state: runtime.state.clone(),
                depth: 0,
            }),
        }
    }

    /// Nested tool installed inside a child runtime at `depth`, sharing the
    /// parent's pool (and therefore the same global concurrency cap).
    pub(crate) fn nested(
        shared: Arc<SubagentShared>,
        state: Arc<RuntimeState>,
        depth: usize,
    ) -> Self {
        Self {
            inner: Arc::new(SubagentHandle {
                shared,
                state,
                depth,
            }),
        }
    }

    /// The pool this tool delegates to. The runtime pushes the profile
    /// catalogue through it via [`SubagentShared::set_profiles`].
    pub fn shared(&self) -> &Arc<SubagentShared> {
        &self.inner.shared
    }
}

/// Parsed `subagent` tool arguments.
struct SubagentArgs {
    task: String,
    name: Option<String>,
    notes: Option<String>,
    /// Optional named profile (`@explore`, `architect`, ...) that scopes the
    /// child's tools, model, thinking level and system prompt.
    profile: Option<String>,
    /// When true, spawn in the background and return immediately with the run
    /// ID; completion is queued back to the parent turn automatically.
    background: bool,
    /// Optional explicit reasoning/thinking level chosen by the Main Agent for
    /// this worker (`off | minimal | low | medium | high | xhigh | max`).
    thinking: Option<porcupine_core::ThinkingLevel>,
}

fn parse_args(args: &serde_json::Value) -> Result<SubagentArgs> {
    let task = args
        .get("task")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(task) = task else {
        return Err(PorcupineError::tool_args(
            "subagent",
            "`task` is required and must be a non-empty string",
        ));
    };
    let name = args
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let notes = args
        .get("notes")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let profile = args
        .get("profile")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().trim_start_matches('@').trim().to_string())
        .filter(|s| !s.is_empty());
    let background = args
        .get("background")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let thinking = args
        .get("thinking")
        .and_then(|v| v.as_str())
        .and_then(porcupine_core::ThinkingLevel::parse);
    Ok(SubagentArgs {
        task,
        name,
        notes,
        profile,
        background,
        thinking,
    })
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

/// Deterministic instruction block for the child worker.
fn child_system_prompt(args: &SubagentArgs, depth: usize) -> String {
    let mut prompt = format!(
        "You are a Porcupine subagent (depth {depth}) working on one self-contained task for a \
parent agent. You share the same tools, workspace and model as the parent but start with a \
fresh context window.\n\
\n\
Rules:\n\
- Work the task to completion with real tool calls. Do not stub, mock or invent results.\n\
- Verify your work before reporting it (run the tests, read the files back, check the output).\n\
- Before stopping (whether completed, blocked, or failed), always send a clear handoff report \
to `@parent` via `send_to_subagent` AND repeat it as your final message:\n\
  - **Outcome:** done / blocked / failed (one-line summary)\n\
  - **What you did:** exact file paths changed, inspected, or key findings\n\
  - **Verification:** exact commands/tests run and their results\n\
  - **Remaining / blockers:** anything unfinished, uncertain, or needing `@parent`'s decision\n\
- Never stop silently or finish with a vague message like \"Done.\".\n\
- If you are genuinely blocked on an ambiguity or design choice, call `ask_question` to ask the \
main orchestrator agent (not the user).\n\
- You can coordinate directly with peer subagents (`@atlas`, `@nova`, etc.) or `@parent` via \
`send_to_subagent` — messages are injected immediately as live steer into the target agent.\n\
- Stay inside the task scope; do not start unrelated refactors.\n"
    );
    if let Some(notes) = &args.notes {
        prompt.push_str("\nParent notes:\n");
        prompt.push_str(notes);
        prompt.push('\n');
    }
    prompt
}

/// Child system prompt with the profile's extra instructions appended.
fn child_system_prompt_with_profile(
    args: &SubagentArgs,
    depth: usize,
    profile: Option<&AgentProfile>,
) -> String {
    let base = child_system_prompt(args, depth);
    match profile {
        Some(profile) => profiles::profile_system_prompt(Some(&base), profile).unwrap_or(base),
        None => base,
    }
}

#[async_trait::async_trait]
impl ToolTrait for SubagentTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "subagent".to_string(),
            description: "Spawn an isolated worker agent with a fresh context window to handle a \
self-contained subtask, then return its final result. The worker shares this workspace, tool set, \
model and approval policy but not the conversation history, so pass the task, the constraints and \
the relevant paths explicitly. Use it to parallelize independent research or implementation work; \
never use it to fake or shortcut work you should do yourself."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "task": {
                        "type": "string",
                        "description": "Complete instructions for the worker: what to do, the constraints, and the relevant paths."
                    },
                    "name": {
                        "type": "string",
                        "description": "Short tag identifying the worker, e.g. `tests` or `docs-audit`."
                    },
                    "notes": {
                        "type": "string",
                        "description": "Extra context, findings or caveats the worker needs up front."
                    },
                    "profile": {
                        "type": "string",
                        "description": "Optional named profile (`@explore`, `@architect`, `@reviewer` or a user profile) that narrows the worker's tool set, model, thinking level and instructions. Read-only profiles never receive mutating tools; omit to inherit the parent's full tool set."
                    },
                    "background": {
                        "type": "boolean",
                        "description": "When true, run this worker asynchronously in the background and return its id immediately; the final report is automatically queued back to the parent when it finishes."
                    },
                    "thinking": {
                        "type": "string",
                        "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                        "description": "Optional reasoning/thinking level for this worker (clamped to the worker model's supported modes). Omit to use the user's subagent thinking setting or inherit the main agent's level."
                    }
                },
                "required": ["task"]
            }),
            risk: ToolRisk::ReadOnly,
            category: "orchestration".to_string(),
        }
    }

    /// Delegation mutates the shared workspace, so it must never run inside the
    /// read-only parallel batch: the agent executes `subagent` calls serially.
    fn read_only(&self) -> bool {
        false
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> std::result::Result<ToolOutput, PorcupineError> {
        let mut parsed = parse_args(&args)?;
        let handle = &self.inner;

        if handle.depth >= MAX_SUBAGENT_DEPTH || ctx.depth >= MAX_SUBAGENT_DEPTH {
            return Ok(ToolOutput::error(format!(
                "subagent depth limit reached (max {MAX_SUBAGENT_DEPTH}): complete this task directly instead of delegating further"
            )));
        }

        // Resolve the optional profile before anything is published so an
        // unknown name fails fast with the list of available profiles instead
        // of starting a misconfigured child.
        let profile: Option<AgentProfile> = match parsed.profile.as_deref() {
            Some(name) => match handle.shared.profile(name) {
                Some(profile) => Some(profile),
                None => {
                    // The runtime may not have pushed the catalogue yet; fall
                    // back to the built-ins so `@explore` works out of the box.
                    match crate::profiles::resolve_profile(&porcupine_core::Config::default(), name)
                    {
                        Some(profile) => Some(profile),
                        None => {
                            let available = if handle.shared.profile_names().is_empty() {
                                crate::profiles::profile_names(&porcupine_core::Config::default())
                            } else {
                                handle.shared.profile_names()
                            };
                            let listing = if available.is_empty() {
                                "no profiles are configured".to_string()
                            } else {
                                format!(
                                    "available profiles: {}",
                                    available
                                        .iter()
                                        .map(|n| format!("@{n}"))
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                )
                            };
                            return Ok(ToolOutput::error(format!(
                                "error: unknown profile '@{name}' ({listing})"
                            )));
                        }
                    }
                }
            },
            None => None,
        };
        if let Some(profile) = &profile {
            // A profile's name is a better default tag than `agent-<n>`.
            if parsed.name.is_none() {
                parsed.name = Some(profile.name.clone());
            }
        }

        let shared = handle.shared.clone();
        let seq = shared.next_seq();
        let name = parsed
            .name
            .clone()
            .unwrap_or_else(|| auto_subagent_name(seq));
        let mut info = SubagentRunInfo::new(
            uuid::Uuid::new_v4().to_string(),
            name,
            truncate_chars(&parsed.task, 400),
            Some(handle.state.session_id.clone()),
        );
        info.phase = "queued".to_string();
        info.status = SubagentStatus::Queued;

        // Publish the queued state before waiting for a permit so backpressure
        // is visible in the UI instead of silently blocking.
        shared.publish(info.clone());

        let child_token = CancellationToken::new();
        shared.register_active(&info.id, child_token.clone());

        let sem = shared.permits.read().clone();
        // Acquire a concurrency permit. Cancellation while queued finishes
        // immediately without starting a child.
        let permit = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                shared.unregister_active(&info.id);
                info.status = SubagentStatus::Cancelled;
                info.phase = "cancelled".to_string();
                info.finished_at = Some(chrono::Utc::now());
                info.error = Some("cancelled before start".to_string());
                shared.publish(info.clone());
                return Ok(ToolOutput::error("error: subagent cancelled before start")
                    .with_metadata(metadata_of(&info, porcupine_core::Usage::default())));
            }
            _ = child_token.cancelled() => {
                shared.unregister_active(&info.id);
                info.status = SubagentStatus::Cancelled;
                info.phase = "cancelled".to_string();
                info.finished_at = Some(chrono::Utc::now());
                info.error = Some("cancelled before start".to_string());
                shared.publish(info.clone());
                return Ok(ToolOutput::error("error: subagent cancelled before start")
                    .with_metadata(metadata_of(&info, porcupine_core::Usage::default())));
            }
            permit = sem.acquire_owned() => permit,
        };

        let permit: OwnedSemaphorePermit = match permit {
            Ok(p) => p,
            Err(_) => {
                shared.unregister_active(&info.id);
                return Ok(ToolOutput::error(
                    "error: subagent pool is closed (runtime shutting down)",
                ));
            }
        };

        // Run the child in a detached task so that a dropped parent tool future
        // (the parent's turn was cancelled mid-tool) still finalises the run
        // record instead of leaving it "Running".
        let is_background = parsed.background;
        let state_clone = handle.state.clone();
        let shared_clone = shared.clone();
        let mut info_clone = info.clone();
        let child_depth = handle.depth + 1;
        let profile_for_child = profile.clone();
        let bridge_parent = ctx.cancel.clone();
        let bridge_token = child_token.clone();
        let runner = tokio::spawn(async move {
            let outcome = run_child(
                state_clone,
                &shared_clone,
                &info_clone,
                parsed,
                child_depth,
                bridge_token.clone(),
                profile_for_child,
            )
            .await;
            drop(permit);
            shared_clone.unregister_active(&info_clone.id);

            let outcome = match outcome {
                Ok(o) => o,
                Err(e) => {
                    info_clone.status = SubagentStatus::Failed;
                    info_clone.phase = "failed".to_string();
                    info_clone.finished_at = Some(chrono::Utc::now());
                    info_clone.error = Some(e.to_string());
                    shared_clone.publish(info_clone.clone());
                    return ToolOutput::error(format!("error: subagent failed: {e}"))
                        .with_metadata(metadata_of(&info_clone, porcupine_core::Usage::default()));
                }
            };

            // Remember the full child output so the persisted record carries
            // the whole final message, not just the 300-char preview.
            shared_clone.remember_output(&info_clone.id, &outcome.text);
            info_clone.status = outcome.status;
            info_clone.steps = outcome.steps;
            info_clone.last_tool = outcome.last_tool.or(info_clone.last_tool);
            info_clone.finished_at = Some(chrono::Utc::now());
            info_clone.phase = match outcome.status {
                SubagentStatus::Done => "done".to_string(),
                SubagentStatus::Cancelled => "cancelled".to_string(),
                _ => "failed".to_string(),
            };
            if outcome.status == SubagentStatus::Done {
                info_clone.result_preview =
                    Some(truncate_chars(&outcome.text, RESULT_PREVIEW_CHARS));
            } else {
                info_clone.error = Some(
                    outcome
                        .error
                        .clone()
                        .unwrap_or_else(|| "subagent failed".to_string()),
                );
            }
            shared_clone.publish(info_clone.clone());

            match outcome.status {
                SubagentStatus::Done => ToolOutput::ok(outcome.text)
                    .with_metadata(metadata_of(&info_clone, outcome.usage)),
                SubagentStatus::Cancelled => ToolOutput::error("error: subagent cancelled")
                    .with_metadata(metadata_of(&info_clone, outcome.usage)),
                _ => ToolOutput::error(format!(
                    "error: subagent failed: {}",
                    outcome.error.unwrap_or_else(|| "unknown error".to_string())
                ))
                .with_metadata(metadata_of(&info_clone, outcome.usage)),
            }
        });

        let bg_id = info.id.clone();
        let bg_name = info.name.clone();
        let bg_task = args
            .get("task")
            .and_then(|v| v.as_str())
            .map(|s| truncate_chars(s.trim(), 160))
            .unwrap_or_else(|| "(subagent task)".to_string());
        let bg_parent_state = self.inner.state.clone();

        // Subagents run independently of Main Agent cancellation — cancelling
        // the Main Agent never kills running subagents. To stop a subagent,
        // the user runs `/kill @<name>` (or `stop_subagent`).
        if is_background {
            tokio::spawn(async move {
                let output = match runner.await {
                    Ok(o) => o,
                    Err(e) => ToolOutput::error(format!("subagent task failed: {e}")),
                };
                let status = if output.is_error {
                    "error"
                } else {
                    "completed"
                };
                let summary_raw = output.content.trim();
                let summary = if summary_raw.is_empty() {
                    "(no summary text returned by subagent)".to_string()
                } else {
                    truncate_chars(summary_raw, 3_500)
                };
                let note = format!(
                    "[subagent @{} ({}) — {}]\nTask: {}\nSummary:\n{}",
                    bg_name, bg_id, status, bg_task, summary
                );
                let mut q = bg_parent_state.follow_ups.lock();
                if q.len() < 64 {
                    q.push_back(note);
                }
            });
            return Ok(ToolOutput::ok(format!(
                "started background subagent '@{}' (id: {}). It runs independently of main-agent cancellation and reports back when finished; use `send_to_subagent` to steer it or `/kill @{}` to stop it.",
                info.name, info.id, info.name
            ))
            .with_metadata(serde_json::json!({
                "subagent_id": info.id,
                "name": info.name,
                "background": true,
            })));
        }

        // Synchronous wait: if the Main Agent turn is cancelled while waiting,
        // detach the subagent to keep running in the background instead of
        // killing it.
        let mut runner = runner;
        tokio::select! {
            biased;
            res = &mut runner => {
                let output = match res {
                    Ok(output) => output,
                    Err(e) => ToolOutput::error(format!("error: subagent task failed: {e}")),
                };
                Ok(output)
            }
            _ = bridge_parent.cancelled() => {
                tokio::spawn(async move {
                    let output = match runner.await {
                        Ok(o) => o,
                        Err(e) => ToolOutput::error(format!("subagent task failed: {e}")),
                    };
                    let preview = truncate_chars(&output.content, 1_200);
                    let note = format!(
                        "[detached subagent @{} ({}) finished]\n{}",
                        bg_name, bg_id, preview
                    );
                    let mut q = bg_parent_state.follow_ups.lock();
                    if q.len() < 16 {
                        q.push_back(note);
                    }
                });
                Ok(ToolOutput::ok(format!(
                    "main turn cancelled; subagent '@{}' (id: {}) continues running in background — use `/kill @{}` to stop it.",
                    info.name, info.id, info.name
                ))
                .with_metadata(serde_json::json!({
                    "subagent_id": info.id,
                    "name": info.name,
                    "detached": true,
                })))
            }
        }
    }
}

/// Send a message to a running subagent's peer/parent mailbox (`send_to_subagent`).
pub struct SendToSubagentTool {
    shared: Arc<SubagentShared>,
    sender: String,
}

impl SendToSubagentTool {
    pub fn new(shared: Arc<SubagentShared>, sender: impl Into<String>) -> Self {
        Self {
            shared,
            sender: sender.into(),
        }
    }
}

#[async_trait::async_trait]
impl ToolTrait for SendToSubagentTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "send_to_subagent".to_string(),
            description: "Send a message or updated instruction to a subagent by its id or @name."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Subagent id or @name." },
                    "message": { "type": "string", "description": "Message to deliver." }
                },
                "required": ["target", "message"]
            }),
            risk: ToolRisk::ReadOnly,
            category: "orchestration".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let target = args
            .get("target")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| PorcupineError::tool_args("send_to_subagent", "`target` is required"))?;
        let message = args
            .get("message")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                PorcupineError::tool_args("send_to_subagent", "`message` is required")
            })?;
        let status = self.shared.post_message(target, &self.sender, message);
        Ok(ToolOutput::ok(format!("{status} ({target})")))
    }
}

/// Stop/cancel a running subagent by its id or @name (`stop_subagent`).
pub struct StopSubagentTool {
    shared: Arc<SubagentShared>,
}

impl StopSubagentTool {
    pub fn new(shared: Arc<SubagentShared>) -> Self {
        Self { shared }
    }
}

#[async_trait::async_trait]
impl ToolTrait for StopSubagentTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "stop_subagent".to_string(),
            description: "Cancel a running background subagent by its id or @name.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Subagent id or @name to stop." }
                },
                "required": ["target"]
            }),
            risk: ToolRisk::ReadOnly,
            category: "orchestration".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let target = args
            .get("target")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| PorcupineError::tool_args("stop_subagent", "`target` is required"))?;
        if self.shared.stop_run(target) {
            Ok(ToolOutput::ok(format!("cancelled subagent {target}")))
        } else {
            Ok(ToolOutput::ok(format!("no active subagent matching '{target}'")))
        }
    }
}

/// Check and drain pending peer/parent messages (`check_messages`).
pub struct CheckMessagesTool {
    shared: Arc<SubagentShared>,
    id: String,
    name: String,
}

impl CheckMessagesTool {
    pub fn new(
        shared: Arc<SubagentShared>,
        id: impl Into<String>,
        name: impl Into<String>,
    ) -> Self {
        Self {
            shared,
            id: id.into(),
            name: name.into(),
        }
    }
}

#[async_trait::async_trait]
impl ToolTrait for CheckMessagesTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "check_messages".to_string(),
            description: "Check and drain any pending messages from the parent or peer subagents."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {}
            }),
            risk: ToolRisk::ReadOnly,
            category: "orchestration".to_string(),
        }
    }

    async fn execute(&self, _args: serde_json::Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let msgs = self.shared.drain_messages(&self.id, &self.name);
        if msgs.is_empty() {
            return Ok(ToolOutput::ok("no pending messages"));
        }
        let body = msgs
            .into_iter()
            .map(|(from, msg)| format!("from {from}: {msg}"))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ToolOutput::ok(body))
    }
}

fn metadata_of(info: &SubagentRunInfo, usage: porcupine_core::Usage) -> serde_json::Value {
    serde_json::json!({
        "subagent_id": info.id,
        "name": info.name,
        "status": info.status.label(),
        "steps": info.steps,
        "last_tool": info.last_tool,
        "usage": {
            "input_tokens": usage.input_tokens,
            "output_tokens": usage.output_tokens,
            "cache_read_tokens": usage.cache_read_tokens,
            "cache_write_tokens": usage.cache_write_tokens,
        },
    })
}

/// Result of a finished (or cancelled) child run.
struct ChildResult {
    status: SubagentStatus,
    text: String,
    error: Option<String>,
    steps: u32,
    last_tool: Option<String>,
    usage: porcupine_core::Usage,
}

/// Build and drive one child runtime.
async fn run_child(
    state: Arc<RuntimeState>,
    shared: &Arc<SubagentShared>,
    info: &SubagentRunInfo,
    args: SubagentArgs,
    depth: usize,
    token: CancellationToken,
    profile: Option<AgentProfile>,
) -> Result<ChildResult> {
    let parent_cfg = state.config_snapshot();
    let custom_subagent_model = state.subagent_model.read().clone();
    let base_model = custom_subagent_model
        .clone()
        .unwrap_or_else(|| state.current_model());

    // Thinking priority: explicit Main Agent `thinking` arg > profile thinking
    // > user's `/settings` subagent_thinking > Main Agent's current level.
    let user_subagent_thinking = *state.subagent_thinking.read();
    let (child_model, raw_thinking) = match &profile {
        Some(profile) => (
            profiles::resolve_profile_model_for_cwd(&parent_cfg.cwd, profile, &base_model),
            args.thinking
                .or(profile.thinking)
                .or(user_subagent_thinking)
                .unwrap_or(parent_cfg.thinking_level),
        ),
        None => (
            base_model.clone(),
            args.thinking
                .or(user_subagent_thinking)
                .unwrap_or(parent_cfg.thinking_level),
        ),
    };
    let child_thinking = child_model.clamp_thinking_level(raw_thinking);
    let child_provider = if custom_subagent_model.is_some()
        && child_model.provider == base_model.provider
    {
        state
            .subagent_provider
            .read()
            .clone()
            .unwrap_or_else(|| state.provider.clone())
    } else {
        state.provider.clone()
    };

    // Child config: same workspace, model, full model context/compaction,
    // unlimited turns (`parent_cfg.max_steps`, default 0), policy and approval;
    // fresh context; `session_id` is the PARENT session id so provider
    // attribution headers (OpenCode Go) carry the live parent session.
    let child_cfg = AgentConfig {
        session_id: parent_cfg.session_id.clone(),
        model: child_model,
        cwd: parent_cfg.cwd.clone(),
        system_prompt: Some(child_system_prompt_with_profile(
            &args,
            depth,
            profile.as_ref(),
        )),
        max_tokens: parent_cfg.max_tokens,
        temperature: parent_cfg.temperature,
        thinking_level: child_thinking,
        mode: parent_cfg.mode,
        max_steps: parent_cfg.max_steps,
        max_subagent_concurrency: parent_cfg.max_subagent_concurrency,
        auto_compact_threshold: parent_cfg.auto_compact_threshold,
        no_session: true,
        session_title: None,
    };

    // Inherit the parent's full tool registry (same tools & tool limits as Main
    // Agent, including extra/MCP tools). Profiled children are strictly scoped
    // so read-only profiles never receive mutating tools.
    let mut base_registry = (*state.registry()).clone();
    base_registry.remove("subagent");
    base_registry.remove("send_to_subagent");
    base_registry.remove("stop_subagent");
    base_registry.remove("check_messages");
    base_registry.remove("ask_question");
    let child_registry = match &profile {
        Some(profile) => profiles::scoped_registry(&base_registry, profile),
        None => base_registry,
    };

    let policy: Arc<PolicyEngine> = state.policy.read().clone();
    let approval: Option<Arc<dyn ApprovalCallback>> = state.approval.read().clone();

    // Bridge the child's events into the parent's subagent stream. The child is
    // created with a forwarding-friendly wrapper: we subscribe to the child's
    // event channel right after construction and mirror progress into the run
    // record.
    let child = AgentRuntime::new(
        child_cfg,
        AgentDeps {
            provider: Arc::new(PinnedProvider {
                inner: child_provider,
                session_id: parent_cfg.session_id.clone(),
            }),
            store: None,
            registry: child_registry,
            policy,
            approval,
            sandbox: state.sandbox,
        },
    )?;

    // Match the parent's Auto-mode LLM advisory gate and compaction ceiling.
    child.set_llm_auto_gate(state.llm_auto_gate_enabled.load(Ordering::Relaxed));
    child.set_auto_compact_max_tokens(state.auto_compact_max_tokens.load(Ordering::Relaxed));

    // Subagents can ask clarifying questions to the Main Agent — never directly
    // to the user. Register `ask_question` backed by `ParentAgentAskCallback`.
    child.state.register_tool(Arc::new(
        porcupine_tools::ask_question::AskQuestionTool::with_callback(Arc::new(
            ParentAgentAskCallback {
                state: state.clone(),
                subagent_name: info.name.clone(),
            },
        )),
    ));

    // Nested delegation is allowed only below the depth limit and never for
    // read-only profiles (which must not spawn unrestricted core-tool children).
    let read_only_profile = profile.as_ref().is_some_and(|p| p.read_only);
    if depth < MAX_SUBAGENT_DEPTH && !read_only_profile {
        child.state.register_tool(Arc::new(SubagentTool::nested(
            shared.clone(),
            state.clone(),
            depth,
        )));
    } else {
        child.state.remove_tool("subagent");
    }
    // Every worker can steer peers (`@name`) and `@parent` directly.
    child.state.register_tool(Arc::new(SendToSubagentTool::new(
        shared.clone(),
        info.name.clone(),
    )));
    child.state.register_deferred_tool(Arc::new(CheckMessagesTool::new(
        shared.clone(),
        info.id.clone(),
        info.name.clone(),
    )));
    shared.register_live_state(&info.id, &info.name, child.state.clone());

    let mut events = child.subscribe();
    let forward_shared = shared.clone();
    let forward_id = info.id.clone();
    let forward_token = token.clone();
    let forwarder = tokio::spawn(async move {
        loop {
            let ev = tokio::select! {
                biased;
                _ = forward_token.cancelled() => break,
                ev = events.recv() => ev,
            };
            let Ok(ev) = ev else {
                // Closed channel: the child is gone.
                break;
            };
            let update = {
                let mut runs = forward_shared.runs.lock();
                runs.iter_mut()
                    .find(|r| r.id == forward_id)
                    .and_then(|run| apply_child_event(run, &ev).then(|| run.clone()))
            };
            if let Some(update) = update {
                forward_shared.publish(update);
            }
        }
    });

    // The child turn is bound to `token` (controlled by `/kill @<name>` or
    // `stop_subagent`), never automatically killed by Main Agent cancellation.
    let outcome = child
        .run_turn_cancellable(&args.task, Some(token.clone()))
        .await;
    shared.unregister_live_state(&info.id, &info.name);
    forwarder.abort();

    match outcome {
        Ok(outcome) => Ok(ChildResult {
            status: if outcome.cancelled {
                SubagentStatus::Cancelled
            } else {
                SubagentStatus::Done
            },
            text: outcome.text,
            error: outcome.cancelled.then(|| "cancelled".to_string()),
            steps: outcome.steps as u32,
            last_tool: None,
            usage: child.usage(),
        }),
        Err(e) => {
            // A provider failure in the child never panics the parent: it is
            // reported as a failed/cancelled run.
            if token.is_cancelled() {
                Ok(ChildResult {
                    status: SubagentStatus::Cancelled,
                    text: String::new(),
                    error: Some(e.to_string()),
                    steps: 0,
                    last_tool: None,
                    usage: child.usage(),
                })
            } else {
                Err(e)
            }
        }
    }
}

/// Timeout for a subagent's clarifying question to the Main Agent.
const PARENT_ASK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Routes subagent `ask_question` calls to the Main Agent (never to the user).
///
/// The Main Agent answers using its active provider, model, and a compact slice
/// of recent parent conversation context, so subagents can resolve ambiguities
/// without interrupting the user.
struct ParentAgentAskCallback {
    state: Arc<RuntimeState>,
    subagent_name: String,
}

impl ParentAgentAskCallback {
    fn build_prompt(&self, request: &AskQuestionRequest) -> String {
        let history_lines: Vec<String> = {
            let messages = self.state.messages.lock();
            messages
                .iter()
                .rev()
                .filter(|m| matches!(m.role, Role::User | Role::Assistant))
                .filter_map(|m| {
                    let text = m.text();
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        return None;
                    }
                    let label = match m.role {
                        Role::User => "User",
                        Role::Assistant => "Assistant",
                        _ => return None,
                    };
                    Some(format!("{label}: {}", truncate_chars(trimmed, 600)))
                })
                .take(8)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect()
        };

        let mut prompt = String::new();
        if !history_lines.is_empty() {
            prompt.push_str("Recent parent conversation context:\n");
            for line in history_lines {
                prompt.push_str(&line);
                prompt.push('\n');
            }
            prompt.push('\n');
        }
        prompt.push_str(&format!(
            "Subagent '@{}' is asking you (the main agent) a clarifying question:\n{}\n",
            self.subagent_name,
            porcupine_tools::ask_question::render_question(request)
        ));
        prompt
    }
}

#[async_trait::async_trait]
impl AskQuestionCallback for ParentAgentAskCallback {
    async fn ask(&self, request: AskQuestionRequest) -> Result<Option<String>> {
        let model = self.state.current_model();
        let session_id = self.state.config_snapshot().session_id;
        let system = format!(
            "You are the main orchestrator agent answering a clarifying question from your \
             subagent '@{}'. Answer directly, concisely, and decisively based on the conversation \
             context and workspace goals. If numbered options are provided, pick the best option \
             (or give a direct concrete instruction). Do NOT ask the user — answer on the main \
             agent's behalf.",
            self.subagent_name
        );
        let completion = CompletionRequest {
            model,
            system: Some(system),
            messages: vec![Message::user(self.build_prompt(&request))],
            tools: Vec::new(),
            max_tokens: Some(512),
            temperature: Some(0.2),
            thinking_level: ThinkingLevel::Off,
            session_id: Some(session_id),
            cache_breakpoints: false,
        };
        let rx = match tokio::time::timeout(
            PARENT_ASK_TIMEOUT,
            self.state.provider.stream(completion),
        )
        .await
        {
            Ok(Ok(rx)) => rx,
            _ => return Ok(None),
        };
        let collected = tokio::time::timeout(PARENT_ASK_TIMEOUT, async move {
            let mut rx = rx;
            let mut text = String::new();
            while let Some(ev) = rx.recv().await {
                match ev {
                    StreamEvent::TextDelta { delta } => {
                        text.push_str(&delta);
                        if text.len() > 4096 {
                            break;
                        }
                    }
                    StreamEvent::Error { .. } => return None,
                    StreamEvent::Done { .. } => break,
                    _ => {}
                }
            }
            Some(text)
        })
        .await;
        match collected {
            Ok(Some(text)) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(trimmed.to_string()))
                }
            }
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use porcupine_core::{Model, ModelCost, ProviderId, ThinkingLevel, WireApi};
    use std::sync::atomic::AtomicUsize;

    /// Provider stub: the pool tests never run a real turn.
    struct NullProvider;

    #[async_trait::async_trait]
    impl Provider for NullProvider {
        async fn stream(&self, _request: CompletionRequest) -> Result<mpsc::Receiver<StreamEvent>> {
            Err(PorcupineError::Provider {
                provider: "null".to_string(),
                message: "not used in tests".to_string(),
                status: None,
                retryable: false,
            })
        }

        fn name(&self) -> &str {
            "null"
        }

        fn supports_model(&self, _model: &Model) -> bool {
            true
        }
    }

    fn test_model() -> Model {
        Model {
            id: "test-model".to_string(),
            name: "Test Model".to_string(),
            provider: ProviderId::new("openai"),
            api: WireApi::OpenAiCompletions,
            base_url: String::new(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: ModelCost::default(),
            context_window: 128_000,
            max_tokens: Some(4_096),
            thinking_level_map: serde_json::Value::Null,
            compat: serde_json::Value::Null,
        }
    }

    fn runtime_in(home: &Path) -> Arc<AgentRuntime> {
        let cfg = AgentConfig {
            session_id: "parent-session".to_string(),
            model: test_model(),
            cwd: home.to_path_buf(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: ThinkingLevel::Off,
            mode: porcupine_core::InteractionMode::Normal,
            max_steps: 1,
            max_subagent_concurrency: 2,
            auto_compact_threshold: 0.85,
            no_session: true,
            session_title: None,
        };
        AgentRuntime::new(
            cfg,
            AgentDeps {
                provider: Arc::new(NullProvider),
                store: None,
                registry: ToolRegistry::core(),
                policy: Arc::new(PolicyEngine::new(porcupine_core::InteractionMode::Normal)),
                approval: None,
                sandbox: false,
            },
        )
        .expect("build runtime")
    }

    fn record(id: &str, tag: &str, status: SubagentStatus, secs: i64) -> SubagentRecord {
        let t = chrono::DateTime::from_timestamp(1_770_000_000 + secs, 0).unwrap();
        SubagentRecord {
            id: id.to_string(),
            tag: tag.to_string(),
            prompt: format!("task for {tag}"),
            status,
            output: format!("output of {tag}"),
            error: None,
            iterations: 3,
            last_tool: Some("bash".to_string()),
            parent_session_id: Some("parent-session".to_string()),
            created_at: t,
            finished_at: Some(t),
        }
    }

    #[test]
    fn sanitize_component_keeps_ids_path_safe() {
        assert_eq!(sanitize_component("abc-123_x.y"), "abc-123_x.y");
        assert_eq!(sanitize_component("../../etc/passwd"), "_.._etc_passwd");
        assert!(!sanitize_component("../../etc/passwd").contains('/'));
        assert_eq!(sanitize_component("   "), "___");
        assert_eq!(sanitize_component(""), "session");
        assert_eq!(sanitize_component("a/b"), "a_b");
    }

    #[test]
    fn write_and_read_records_roundtrip_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = subagent_records_dir(tmp.path()).join("parent-session");
        let rec = record("run-1", "@tests", SubagentStatus::Done, 0);
        write_record(&dir, &rec).unwrap();
        let path = dir.join("run-1.json");
        assert!(path.exists(), "record file at {}", path.display());

        // Raw JSON carries the documented fields.
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for key in [
            "id",
            "tag",
            "prompt",
            "status",
            "output",
            "iterations",
            "created_at",
            "finished_at",
        ] {
            assert!(raw.get(key).is_some(), "missing key {key} in {raw}");
        }
        assert_eq!(raw["status"], "done");

        let records = read_records_in(&dir);
        assert_eq!(records, vec![rec]);
        // Malformed files are skipped, not fatal.
        std::fs::write(dir.join("garbage.json"), "{not json").unwrap();
        std::fs::write(dir.join("notes.txt"), "ignored").unwrap();
        assert_eq!(read_records_in(&dir).len(), 1);
        // Missing directory -> empty list.
        assert!(read_records_in(&dir.join("nope")).is_empty());
    }

    #[test]
    fn persistence_is_disabled_by_default_and_configurable() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = runtime_in(tmp.path());
        assert!(rt.subagents.records_dir().is_none());
        assert!(rt.subagents.records().is_empty());
        assert!(rt.subagents.recall("anything").is_none());

        rt.subagents
            .configure_persistence(tmp.path().to_path_buf(), "sess/weird".to_string());
        let dir = rt.subagents.records_dir().unwrap();
        assert_eq!(dir, subagent_records_dir(tmp.path()).join("sess_weird"));
        assert_eq!(
            dir,
            tmp.path().join("subagents").join("sess_weird"),
            "records live under <home>/subagents/<parent session id>/"
        );

        rt.subagents.clear_persistence();
        assert!(rt.subagents.records_dir().is_none());
    }

    #[test]
    fn recall_finds_persisted_records_by_id_prefix_and_tag() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = runtime_in(tmp.path());
        rt.subagents
            .configure_persistence(tmp.path().to_path_buf(), "parent-session".to_string());
        let dir = rt.subagents.records_dir().unwrap();
        let done = record(
            "aaaa1111-0000-0000-0000-000000000001",
            "tests",
            SubagentStatus::Done,
            1,
        );
        let failed = record(
            "bbbb2222-0000-0000-0000-000000000002",
            "docs-audit",
            SubagentStatus::Failed,
            2,
        );
        write_record(&dir, &done).unwrap();
        write_record(&dir, &failed).unwrap();

        // Exact id.
        let hit = rt.subagents.recall(&done.id).expect("exact id recall");
        assert_eq!(hit.tag, "tests");
        assert_eq!(hit.status, SubagentStatus::Done);
        assert_eq!(hit.output, "output of tests");
        assert_eq!(hit.iterations, 3);
        assert!(hit.is_terminal());

        // Id prefix.
        let hit = rt.subagents.recall("bbbb2222").expect("prefix recall");
        assert_eq!(hit.id, failed.id);
        assert_eq!(hit.status, SubagentStatus::Failed);

        // Tag with and without the `@` sigil, case-insensitively.
        assert_eq!(rt.subagents.recall("@docs-audit").unwrap().id, failed.id);
        assert_eq!(rt.subagents.recall("docs-audit").unwrap().id, failed.id);
        assert_eq!(rt.subagents.recall("@TESTS").unwrap().id, done.id);

        // Unknown needles.
        assert!(rt.subagents.recall("zzzz").is_none());
        assert!(
            rt.subagents.recall("ab").is_none(),
            "2-char prefix is too short"
        );
        assert!(rt.subagents.recall("").is_none());
        assert!(rt.subagents.recall("   ").is_none());

        // `records()` lists both, newest first.
        let all = rt.subagents.records();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, failed.id);
    }

    #[test]
    fn recall_reads_only_the_configured_parent_session_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = runtime_in(tmp.path());
        rt.subagents
            .configure_persistence(tmp.path().to_path_buf(), "session-a".to_string());
        let dir_a = rt.subagents.records_dir().unwrap();
        write_record(&dir_a, &record("run-a", "alpha", SubagentStatus::Done, 1)).unwrap();

        // Another parent session's records must not leak in.
        rt.subagents
            .configure_persistence(tmp.path().to_path_buf(), "session-b".to_string());
        assert!(rt.subagents.recall("run-a").is_none());
        assert!(rt.subagents.recall("@alpha").is_none());
        assert!(rt.subagents.records().is_empty());

        // Switching back finds them again.
        rt.subagents
            .configure_persistence(tmp.path().to_path_buf(), "session-a".to_string());
        assert_eq!(rt.subagents.recall("@alpha").unwrap().id, "run-a");
    }

    #[test]
    fn recall_prefers_the_in_memory_run_over_the_persisted_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = runtime_in(tmp.path());
        rt.subagents
            .configure_persistence(tmp.path().to_path_buf(), "parent-session".to_string());
        let dir = rt.subagents.records_dir().unwrap();
        // Same id on disk, saying it finished; memory says it is still running.
        write_record(&dir, &record("live-run", "worker", SubagentStatus::Done, 1)).unwrap();
        let mut info = SubagentRunInfo::new(
            "live-run",
            "worker",
            "do the thing",
            Some("parent-session".into()),
        );
        info.status = SubagentStatus::Running;
        rt.subagents.publish(info);

        let hit = rt.subagents.recall("live-run").expect("live recall");
        assert_eq!(hit.status, SubagentStatus::Running);
        assert!(!hit.is_terminal());
        assert_eq!(hit.prompt, "do the thing");
        // Also reachable by tag through the live record.
        assert_eq!(rt.subagents.recall("@worker").unwrap().id, "live-run");
    }

    #[test]
    fn terminal_publish_persists_a_record_with_the_full_output() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = runtime_in(tmp.path());
        rt.subagents
            .configure_persistence(tmp.path().to_path_buf(), "parent-session".to_string());
        let dir = rt.subagents.records_dir().unwrap();

        // A queued/running publish writes nothing.
        let mut info = SubagentRunInfo::new(
            "run-done",
            "tests",
            "run the test suite and report",
            Some("parent-session".into()),
        );
        rt.subagents.publish(info.clone());
        assert!(
            read_records_in(&dir).is_empty(),
            "active runs are not persisted"
        );

        // Full output remembered, then the terminal publish writes the file.
        let full = "x".repeat(RESULT_PREVIEW_CHARS * 3);
        rt.subagents.remember_output(&info.id, &full);
        info.status = SubagentStatus::Done;
        info.phase = "done".to_string();
        info.steps = 7;
        info.last_tool = Some("bash".to_string());
        info.finished_at = Some(chrono::Utc::now());
        info.result_preview = Some(truncate_chars(&full, RESULT_PREVIEW_CHARS));
        rt.subagents.publish(info.clone());

        let path = dir.join("run-done.json");
        assert!(path.exists(), "expected {}", path.display());
        let on_disk: SubagentRecord =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(on_disk.id, "run-done");
        assert_eq!(on_disk.tag, "tests");
        assert_eq!(on_disk.status, SubagentStatus::Done);
        assert_eq!(on_disk.iterations, 7);
        assert_eq!(on_disk.last_tool.as_deref(), Some("bash"));
        assert_eq!(on_disk.finished_at, info.finished_at);
        assert_eq!(on_disk.prompt, "run the test suite and report");
        // The record keeps the whole final output, not the 300-char preview.
        assert_eq!(on_disk.output.len(), full.len());
        assert_eq!(on_disk.output, full);

        // A failed run persists its error too.
        let mut failed = SubagentRunInfo::new(
            "run-failed",
            "docs",
            "audit docs",
            Some("parent-session".into()),
        );
        failed.status = SubagentStatus::Failed;
        failed.error = Some("provider exploded".to_string());
        failed.finished_at = Some(chrono::Utc::now());
        rt.subagents.publish(failed);
        let rec = rt
            .subagents
            .recall("run-failed")
            .expect("persisted failed run");
        assert_eq!(rec.status, SubagentStatus::Failed);
        assert_eq!(rec.error.as_deref(), Some("provider exploded"));
        assert_eq!(rec.output, "");
    }

    #[test]
    fn huge_outputs_are_truncated_in_the_persisted_record() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = runtime_in(tmp.path());
        rt.subagents
            .configure_persistence(tmp.path().to_path_buf(), "parent-session".to_string());
        let mut info = SubagentRunInfo::new(
            "run-huge",
            "big",
            "p".repeat(RECORD_PROMPT_CHARS * 2),
            Some("parent-session".into()),
        );
        let huge = "y".repeat(RECORD_OUTPUT_CHARS * 2);
        rt.subagents.remember_output(&info.id, &huge);
        info.status = SubagentStatus::Done;
        info.finished_at = Some(chrono::Utc::now());
        rt.subagents.publish(info);

        let rec = rt.subagents.recall("run-huge").unwrap();
        // `truncate_chars` keeps `max` characters and appends the ellipsis.
        assert_eq!(rec.output.chars().count(), RECORD_OUTPUT_CHARS + 1);
        assert!(rec.output.ends_with('…'));
        assert!(rec.output.chars().count() < huge.chars().count());
        assert_eq!(rec.prompt.chars().count(), RECORD_PROMPT_CHARS + 1);
        assert!(rec.prompt.ends_with('…'));
    }

    #[test]
    fn nothing_is_persisted_when_persistence_is_not_configured() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = runtime_in(tmp.path());
        let mut info = SubagentRunInfo::new("run-x", "w", "task", Some("parent-session".into()));
        info.status = SubagentStatus::Done;
        info.finished_at = Some(chrono::Utc::now());
        rt.subagents.publish(info);
        assert!(!tmp.path().join("subagents").exists());
        // The run is still recallable from memory.
        assert_eq!(
            rt.subagents.recall("@w").unwrap().status,
            SubagentStatus::Done
        );
    }

    #[tokio::test]
    async fn kill_cancels_a_matching_active_run_by_id_prefix_and_tag() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = runtime_in(tmp.path());

        // Register three active runs: two by id prefix, one by tag.
        let token_a = CancellationToken::new();
        let token_b = CancellationToken::new();
        let token_c = CancellationToken::new();
        for (id, tag, token) in [
            ("aaaa1111-run", "tests", &token_a),
            ("aaaa1111-other", "docs", &token_b),
            ("cccc3333-run", "builder", &token_c),
        ] {
            let mut info = SubagentRunInfo::new(id, tag, "task", Some("parent-session".into()));
            info.status = SubagentStatus::Running;
            rt.subagents.publish(info);
            rt.subagents.register_active(id, token.clone());
        }

        // Kill by tag hits only the matching run.
        assert!(rt.subagents.kill("@builder"));
        assert!(token_c.is_cancelled());
        assert!(!token_a.is_cancelled());
        assert!(!token_b.is_cancelled());

        // Unknown needles report false and cancel nothing.
        assert!(!rt.subagents.kill("zzzz"));
        assert!(!rt.subagents.kill(""));
        assert!(!rt.subagents.kill("@nobody"));
        assert!(!token_a.is_cancelled());

        // A prefix that matches two active runs cancels both, and a `kill`
        // afterwards has nothing left to cancel for them.
        assert!(rt.subagents.kill("aaaa1111"));
        assert!(token_a.is_cancelled());
        assert!(token_b.is_cancelled());
        assert!(rt.subagents.kill("@tests"));
        let _ = &mut *rt.subagents.active.lock();
    }

    #[tokio::test]
    async fn kill_of_an_unknown_or_finished_run_returns_false() {
        let tmp = tempfile::tempdir().unwrap();
        let rt = runtime_in(tmp.path());
        assert!(!rt.subagents.kill("does-not-exist"));

        // A finished run lives in the snapshot but not in the active list.
        let mut info = SubagentRunInfo::new(
            "finished-run",
            "done-tag",
            "task",
            Some("parent-session".into()),
        );
        info.status = SubagentStatus::Done;
        info.finished_at = Some(chrono::Utc::now());
        rt.subagents.publish(info);
        assert!(!rt.subagents.kill("finished-run"));
        assert!(!rt.subagents.kill("@done-tag"));
    }

    #[test]
    fn id_and_tag_matching_rules() {
        assert!(id_matches("abcdef12", "abcdef12"));
        assert!(id_matches("abcdef12", "abc"));
        assert!(
            !id_matches("abcdef12", "ab"),
            "prefix < 3 chars is rejected"
        );
        assert!(!id_matches("abcdef12", "zzz"));
        assert!(tag_matches("tests", "@tests"));
        assert!(tag_matches("tests", "tests"));
        assert!(tag_matches("tests", "@TESTS"));
        assert!(tag_matches("agent-1", "#agent-1"));
        assert!(!tag_matches("tests", ""));
        assert!(!tag_matches("", "@tests"));
        assert!(!tag_matches("tests", "@other"));
    }

    #[test]
    fn record_is_serde_roundtrip_and_counters_are_deterministic() {
        let rec = record("r1", "@t", SubagentStatus::Cancelled, 5);
        let json = serde_json::to_string(&rec).unwrap();
        let back: SubagentRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back, rec);
        // Missing optional fields deserialize with defaults.
        let minimal = serde_json::json!({"id": "r2", "status": "done"});
        let parsed: SubagentRecord = serde_json::from_value(minimal).unwrap();
        assert_eq!(parsed.tag, "");
        assert_eq!(parsed.output, "");
        assert_eq!(parsed.iterations, 0);
        assert!(parsed.finished_at.is_none());
        let _ = AtomicUsize::new(0);
    }

    struct CaptureProvider {
        reply: String,
        seen_models: Mutex<Vec<String>>,
        seen_prompts: Mutex<Vec<String>>,
    }

    impl CaptureProvider {
        fn new(reply: impl Into<String>) -> Self {
            Self {
                reply: reply.into(),
                seen_models: Mutex::new(Vec::new()),
                seen_prompts: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl Provider for CaptureProvider {
        async fn stream(&self, request: CompletionRequest) -> Result<mpsc::Receiver<StreamEvent>> {
            self.seen_models.lock().push(request.model.id.clone());
            if let Some(last) = request.messages.last() {
                self.seen_prompts.lock().push(last.text());
            }
            let (tx, rx) = mpsc::channel(8);
            let reply = self.reply.clone();
            tokio::spawn(async move {
                let _ = tx.send(StreamEvent::TextDelta { delta: reply }).await;
                let _ = tx
                    .send(StreamEvent::Done {
                        stop_reason: "stop".to_string(),
                    })
                    .await;
            });
            Ok(rx)
        }

        fn name(&self) -> &str {
            "capture"
        }

        fn supports_model(&self, _model: &Model) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn parent_agent_ask_callback_answers_via_parent_provider_not_user() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = Arc::new(CaptureProvider::new("Use option 2: SQLite."));
        let cfg = AgentConfig {
            session_id: "parent-session".to_string(),
            model: test_model(),
            cwd: tmp.path().to_path_buf(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: ThinkingLevel::Off,
            mode: porcupine_core::InteractionMode::Auto,
            max_steps: 4,
            max_subagent_concurrency: 2,
            auto_compact_threshold: 0.85,
            no_session: true,
            session_title: None,
        };
        let rt = AgentRuntime::new(
            cfg,
            AgentDeps {
                provider: provider.clone(),
                store: None,
                registry: ToolRegistry::core(),
                policy: Arc::new(PolicyEngine::new(porcupine_core::InteractionMode::Auto)),
                approval: None,
                sandbox: false,
            },
        )
        .unwrap();
        rt.state
            .messages
            .lock()
            .push(Message::user("Keep storage lightweight and local."));

        let cb = ParentAgentAskCallback {
            state: rt.state.clone(),
            subagent_name: "storage-worker".to_string(),
        };
        let answer = cb
            .ask(AskQuestionRequest {
                question: "Which backend should I use?".to_string(),
                options: vec!["Postgres".to_string(), "SQLite".to_string()],
                allow_free_text: true,
            })
            .await
            .unwrap();

        assert_eq!(answer.as_deref(), Some("Use option 2: SQLite."));
        let prompts = provider.seen_prompts.lock();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("Keep storage lightweight and local."));
        assert!(prompts[0].contains("Subagent '@storage-worker'"));
        assert!(prompts[0].contains("Which backend should I use?"));
        assert!(prompts[0].contains("2. SQLite"));
    }

    #[tokio::test]
    async fn subagent_model_override_uses_configured_model_when_set_and_inherits_when_none() {
        let tmp = tempfile::tempdir().unwrap();
        let parent_provider = Arc::new(CaptureProvider::new("from-parent-provider"));
        let sub_provider = Arc::new(CaptureProvider::new("from-subagent-provider"));
        let parent_model = test_model();
        let mut custom_model = test_model();
        custom_model.id = "custom-fast-subagent".to_string();

        let cfg = AgentConfig {
            session_id: "parent-session".to_string(),
            model: parent_model.clone(),
            cwd: tmp.path().to_path_buf(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: ThinkingLevel::Off,
            mode: porcupine_core::InteractionMode::Auto,
            max_steps: 4,
            max_subagent_concurrency: 2,
            auto_compact_threshold: 0.85,
            no_session: true,
            session_title: None,
        };
        let rt = AgentRuntime::new(
            cfg,
            AgentDeps {
                provider: parent_provider.clone(),
                store: None,
                registry: ToolRegistry::core(),
                policy: Arc::new(PolicyEngine::new(porcupine_core::InteractionMode::Auto)),
                approval: None,
                sandbox: false,
            },
        )
        .unwrap();

        // 1. Default (not set): child inherits parent model & provider.
        let info = SubagentRunInfo::new("r-inherit", "worker", "say hi", None);
        let res = run_child(
            rt.state.clone(),
            &rt.subagents,
            &info,
            SubagentArgs {
                task: "say hi".to_string(),
                name: Some("worker".to_string()),
                notes: None,
                profile: None,
                background: false,
                thinking: None,
            },
            1,
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(res.text, "from-parent-provider");
        assert_eq!(
            parent_provider.seen_models.lock().as_slice(),
            &[parent_model.id.as_str()]
        );

        // 2. Override set via /settings: child uses configured subagent model & provider.
        rt.set_subagent_model(Some(custom_model.clone()), Some(sub_provider.clone()));
        let info2 = SubagentRunInfo::new("r-custom", "worker2", "say hi", None);
        let res2 = run_child(
            rt.state.clone(),
            &rt.subagents,
            &info2,
            SubagentArgs {
                task: "say hi".to_string(),
                name: Some("worker2".to_string()),
                notes: None,
                profile: None,
                background: false,
                thinking: None,
            },
            1,
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(res2.text, "from-subagent-provider");
        assert_eq!(
            sub_provider.seen_models.lock().as_slice(),
            &["custom-fast-subagent"]
        );
    }
}
