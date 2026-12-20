//! Background Tooling Engine: tracks long-running shell commands that either
//! started with `background: true` or exceeded the auto-background threshold
//! (default 10 seconds), with bounded ring-buffer log capture, stdin input,
//! OS process-group cleanup, and reactive completion notifications.

use crate::util::{object_schema, opt_bool, opt_u64, req_str};
use async_trait::async_trait;
use porcupine_core::{Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{broadcast, oneshot};

/// Default threshold after which a running `bash` command automatically detaches
/// into the background so the agent can keep working (10 seconds).
pub const DEFAULT_AUTO_BACKGROUND_MS: u64 = 10_000;

/// Per-stream ring buffer capacity (1 MiB).
pub const RING_BUFFER_CAPACITY: usize = 1024 * 1024;

/// Bounded byte ring buffer for live stdout/stderr capture.
#[derive(Debug, Default)]
pub struct RingBuffer {
    buf: VecDeque<u8>,
    capacity: usize,
    total_bytes: usize,
    truncated: bool,
}

impl RingBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(capacity.min(64 * 1024)),
            capacity: capacity.max(1024),
            total_bytes: 0,
            truncated: false,
        }
    }

    pub fn push_bytes(&mut self, data: &[u8]) {
        self.total_bytes += data.len();
        if data.len() > self.capacity {
            self.buf.clear();
            let start = data.len() - self.capacity;
            self.buf.extend(&data[start..]);
            self.truncated = true;
            return;
        }
        let overflow = (self.buf.len() + data.len()).saturating_sub(self.capacity);
        if overflow > 0 {
            self.buf.drain(..overflow);
            self.truncated = true;
        }
        self.buf.extend(data);
    }

    pub fn snapshot_string(&self) -> String {
        let bytes: Vec<u8> = self.buf.iter().copied().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }
}

/// Continuously drain an async reader into a shared [`RingBuffer`].
pub async fn pump_into_ring<R: AsyncRead + Unpin>(mut reader: R, target: Arc<Mutex<RingBuffer>>) {
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                if let Ok(mut guard) = target.lock() {
                    guard.push_bytes(&chunk[..n]);
                }
            }
            Err(_) => break,
        }
    }
}

/// Lifecycle state of a background command.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTaskStatus {
    Running,
    Completed,
    Killed,
    TimedOut,
}

impl BackgroundTaskStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Killed => "killed",
            Self::TimedOut => "timed_out",
        }
    }
}

/// Reactive notification emitted when a background task changes state.
#[derive(Debug, Clone)]
pub struct BackgroundTaskEvent {
    pub id: String,
    pub command: String,
    pub status: BackgroundTaskStatus,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub tail: String,
}

/// Read-only snapshot of a tracked background task.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BackgroundTaskSummary {
    pub id: String,
    pub command: String,
    pub cwd: String,
    pub pid: Option<u32>,
    pub status: BackgroundTaskStatus,
    pub exit_code: Option<i32>,
    pub elapsed_ms: u64,
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
}

struct TaskEntry {
    id: String,
    command: String,
    cwd: PathBuf,
    pid: Option<u32>,
    started: Instant,
    finished_ms: Option<u64>,
    status: BackgroundTaskStatus,
    exit_code: Option<i32>,
    stdout: Arc<Mutex<RingBuffer>>,
    stderr: Arc<Mutex<RingBuffer>>,
    stdin: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
    kill_tx: Option<oneshot::Sender<()>>,
}

impl TaskEntry {
    fn summary(&self) -> BackgroundTaskSummary {
        let stdout_bytes = self.stdout.lock().map(|g| g.total_bytes()).unwrap_or(0);
        let stderr_bytes = self.stderr.lock().map(|g| g.total_bytes()).unwrap_or(0);
        BackgroundTaskSummary {
            id: self.id.clone(),
            command: self.command.clone(),
            cwd: self.cwd.display().to_string(),
            pid: self.pid,
            status: self.status.clone(),
            exit_code: self.exit_code,
            elapsed_ms: self
                .finished_ms
                .unwrap_or_else(|| self.started.elapsed().as_millis() as u64),
            stdout_bytes,
            stderr_bytes,
        }
    }
}

/// Coordinates all backgrounded shell commands for a `ToolRegistry` / session.
#[derive(Clone)]
pub struct BackgroundTaskManager {
    inner: Arc<BackgroundInner>,
}

struct BackgroundInner {
    next_id: AtomicU64,
    tasks: Mutex<BTreeMap<String, TaskEntry>>,
    events: broadcast::Sender<BackgroundTaskEvent>,
}

impl std::fmt::Debug for BackgroundTaskManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundTaskManager")
            .field("count", &self.list().len())
            .finish()
    }
}

impl Default for BackgroundTaskManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for BackgroundInner {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.tasks.lock() {
            for entry in guard.values_mut() {
                if entry.status == BackgroundTaskStatus::Running {
                    if let Some(tx) = entry.kill_tx.take() {
                        let _ = tx.send(());
                    }
                    if let Some(pid) = entry.pid {
                        kill_pid_group(pid);
                    }
                }
            }
        }
    }
}

/// Kill the entire OS process group headed by `pid` (best-effort).
#[cfg(unix)]
pub fn kill_pid_group(pid: u32) {
    let pgid = pid as libc::pid_t;
    if pgid > 0 {
        unsafe {
            let _ = libc::killpg(pgid, libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
pub fn kill_pid_group(_pid: u32) {}

impl BackgroundTaskManager {
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            inner: Arc::new(BackgroundInner {
                next_id: AtomicU64::new(1),
                tasks: Mutex::new(BTreeMap::new()),
                events,
            }),
        }
    }

    /// Subscribe to reactive background task completion/kill notifications.
    pub fn subscribe(&self) -> broadcast::Receiver<BackgroundTaskEvent> {
        self.inner.events.subscribe()
    }

    /// Adopt a live running child process (spawned in its own process group) into
    /// the background manager and return its assigned task id (e.g. `bg-1`).
    #[allow(clippy::too_many_arguments)]
    pub fn adopt(
        &self,
        mut child: Child,
        stdin: Option<ChildStdin>,
        stdout: Arc<Mutex<RingBuffer>>,
        stderr: Arc<Mutex<RingBuffer>>,
        command: String,
        cwd: PathBuf,
        started: Instant,
        remaining_timeout: Duration,
    ) -> String {
        let n = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("bg-{n}");
        let pid = child.id();
        let (kill_tx, kill_rx) = oneshot::channel::<()>();

        let entry = TaskEntry {
            id: id.clone(),
            command: command.clone(),
            cwd,
            pid,
            started,
            finished_ms: None,
            status: BackgroundTaskStatus::Running,
            exit_code: None,
            stdout: Arc::clone(&stdout),
            stderr: Arc::clone(&stderr),
            stdin: Arc::new(tokio::sync::Mutex::new(stdin)),
            kill_tx: Some(kill_tx),
        };
        if let Ok(mut guard) = self.inner.tasks.lock() {
            guard.insert(id.clone(), entry);
        }

        let inner = Arc::clone(&self.inner);
        let task_id = id.clone();
        tokio::spawn(async move {
            let mut killed = false;
            let mut timed_out = false;
            let deadline = tokio::time::Instant::now() + remaining_timeout;

            let wait_res = tokio::select! {
                biased;
                _ = kill_rx => {
                    killed = true;
                    None
                }
                res = tokio::time::timeout_at(deadline, child.wait()) => {
                    match res {
                        Ok(status) => Some(status),
                        Err(_) => {
                            timed_out = true;
                            None
                        }
                    }
                }
            };

            let exit_code = if killed || timed_out {
                if let Some(p) = pid {
                    kill_pid_group(p);
                }
                let _ = child.kill().await;
                let _ = child.wait().await;
                None
            } else {
                match wait_res {
                    Some(Ok(status)) => status.code(),
                    _ => None,
                }
            };

            let status = if killed {
                BackgroundTaskStatus::Killed
            } else if timed_out {
                BackgroundTaskStatus::TimedOut
            } else {
                BackgroundTaskStatus::Completed
            };
            let duration_ms = started.elapsed().as_millis() as u64;

            // Brief drain for stdout/stderr pumps.
            tokio::time::sleep(Duration::from_millis(25)).await;
            let tail = combine_tail(&stdout, &stderr, 20);

            if let Ok(mut guard) = inner.tasks.lock() {
                if let Some(t) = guard.get_mut(&task_id) {
                    t.status = status.clone();
                    t.exit_code = exit_code;
                    t.finished_ms = Some(duration_ms);
                    t.kill_tx = None;
                }
            }

            let _ = inner.events.send(BackgroundTaskEvent {
                id: task_id,
                command,
                status,
                exit_code,
                duration_ms,
                tail,
            });
        });

        id
    }

    pub fn list(&self) -> Vec<BackgroundTaskSummary> {
        let Ok(guard) = self.inner.tasks.lock() else {
            return Vec::new();
        };
        guard.values().map(TaskEntry::summary).collect()
    }

    pub fn get_logs(&self, id: &str, tail_lines: usize) -> Option<(BackgroundTaskSummary, String)> {
        let guard = self.inner.tasks.lock().ok()?;
        let entry = guard.get(id)?;
        let summary = entry.summary();
        let text = combine_tail(&entry.stdout, &entry.stderr, tail_lines);
        Some((summary, text))
    }

    pub async fn send_input(&self, id: &str, input: &str) -> std::result::Result<(), String> {
        let stdin_arc = {
            let guard = self
                .inner
                .tasks
                .lock()
                .map_err(|_| "background manager lock poisoned".to_string())?;
            let entry = guard
                .get(id)
                .ok_or_else(|| format!("unknown background task '{id}'"))?;
            if entry.status != BackgroundTaskStatus::Running {
                return Err(format!(
                    "background task '{id}' is not running (status: {})",
                    entry.status.as_str()
                ));
            }
            Arc::clone(&entry.stdin)
        };
        let mut guard = stdin_arc.lock().await;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| format!("stdin is closed for background task '{id}'"))?;
        stdin
            .write_all(input.as_bytes())
            .await
            .map_err(|e| format!("failed to write stdin to '{id}': {e}"))?;
        stdin
            .flush()
            .await
            .map_err(|e| format!("failed to flush stdin for '{id}': {e}"))?;
        Ok(())
    }

    pub fn kill(&self, id: &str) -> std::result::Result<BackgroundTaskSummary, String> {
        let mut guard = self
            .inner
            .tasks
            .lock()
            .map_err(|_| "background manager lock poisoned".to_string())?;
        let entry = guard
            .get_mut(id)
            .ok_or_else(|| format!("unknown background task '{id}'"))?;
        if entry.status == BackgroundTaskStatus::Running {
            if let Some(tx) = entry.kill_tx.take() {
                let _ = tx.send(());
            }
            if let Some(pid) = entry.pid {
                kill_pid_group(pid);
            }
            entry.status = BackgroundTaskStatus::Killed;
            entry.finished_ms = Some(entry.started.elapsed().as_millis() as u64);
        }
        Ok(entry.summary())
    }

    pub fn kill_all(&self) {
        if let Ok(mut guard) = self.inner.tasks.lock() {
            for entry in guard.values_mut() {
                if entry.status == BackgroundTaskStatus::Running {
                    if let Some(tx) = entry.kill_tx.take() {
                        let _ = tx.send(());
                    }
                    if let Some(pid) = entry.pid {
                        kill_pid_group(pid);
                    }
                    entry.status = BackgroundTaskStatus::Killed;
                    entry.finished_ms = Some(entry.started.elapsed().as_millis() as u64);
                }
            }
        }
    }
}

fn combine_tail(
    stdout: &Arc<Mutex<RingBuffer>>,
    stderr: &Arc<Mutex<RingBuffer>>,
    tail_lines: usize,
) -> String {
    let out = stdout
        .lock()
        .map(|g| g.snapshot_string())
        .unwrap_or_default();
    let err = stderr
        .lock()
        .map(|g| g.snapshot_string())
        .unwrap_or_default();
    let mut combined = String::new();
    if !out.is_empty() {
        combined.push_str(&out);
        if !out.ends_with('\n') {
            combined.push('\n');
        }
    }
    if !err.is_empty() {
        if !combined.is_empty() {
            combined.push_str("--- stderr ---\n");
        }
        combined.push_str(&err);
        if !err.ends_with('\n') {
            combined.push('\n');
        }
    }
    if tail_lines == 0 {
        return combined;
    }
    let lines: Vec<&str> = combined.lines().collect();
    if lines.len() <= tail_lines {
        combined
    } else {
        let skipped = lines.len() - tail_lines;
        format!(
            "… [{skipped} earlier lines omitted]\n{}\n",
            lines[lines.len() - tail_lines..].join("\n")
        )
    }
}

// ---------------------------------------------------------------------------
// Companion tools: bg_list, bg_logs, bg_send_input, bg_kill
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BgListTool {
    manager: BackgroundTaskManager,
}

impl BgListTool {
    pub fn new(manager: BackgroundTaskManager) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl ToolTrait for BgListTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bg_list".to_string(),
            description: "List all backgrounded shell commands with status, pid, elapsed time, and exit code."
                .to_string(),
            parameters: object_schema(serde_json::json!({}), &[]),
            risk: ToolRisk::ReadOnly,
            category: "execution".to_string(),
        }
    }

    async fn execute(&self, _args: serde_json::Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let tasks = self.manager.list();
        if tasks.is_empty() {
            return Ok(ToolOutput::ok("No background tasks.")
                .with_metadata(serde_json::json!({ "tasks": [] })));
        }
        let mut lines = Vec::with_capacity(tasks.len());
        for t in &tasks {
            let exit = t
                .exit_code
                .map(|c| format!(" exit={c}"))
                .unwrap_or_default();
            lines.push(format!(
                "{} [{}]{} ({:.1}s) — {}",
                t.id,
                t.status.as_str(),
                exit,
                t.elapsed_ms as f64 / 1000.0,
                t.command
            ));
        }
        Ok(ToolOutput::ok(lines.join("\n")).with_metadata(serde_json::json!({ "tasks": tasks })))
    }
}

#[derive(Debug, Clone)]
pub struct BgLogsTool {
    manager: BackgroundTaskManager,
}

impl BgLogsTool {
    pub fn new(manager: BackgroundTaskManager) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl ToolTrait for BgLogsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bg_logs".to_string(),
            description:
                "Inspect status and recent stdout/stderr logs of a backgrounded shell command."
                    .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "id": { "type": "string", "description": "Background task id (e.g. bg-1)" },
                    "tail_lines": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Number of recent lines to return (default 80)" }
                }),
                &["id"],
            ),
            risk: ToolRisk::ReadOnly,
            category: "execution".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let id = req_str(&args, "bg_logs", "id")?;
        let tail_lines = opt_u64(&args, "tail_lines", 80).clamp(1, 500) as usize;
        match self.manager.get_logs(&id, tail_lines) {
            Some((summary, logs)) => {
                let header = format!(
                    "{} [{}] exit={:?} ({:.1}s) — {}",
                    summary.id,
                    summary.status.as_str(),
                    summary.exit_code,
                    summary.elapsed_ms as f64 / 1000.0,
                    summary.command
                );
                let body = if logs.trim().is_empty() {
                    "(no output yet)".to_string()
                } else {
                    logs
                };
                Ok(ToolOutput::ok(format!("{header}\n{body}"))
                    .with_metadata(serde_json::json!({ "task": summary })))
            }
            None => Ok(ToolOutput::error(format!("bg_logs: unknown task '{id}'"))),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BgSendInputTool {
    manager: BackgroundTaskManager,
}

impl BgSendInputTool {
    pub fn new(manager: BackgroundTaskManager) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl ToolTrait for BgSendInputTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bg_send_input".to_string(),
            description: "Send text to the stdin of a running backgrounded shell command."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "id": { "type": "string", "description": "Background task id (e.g. bg-1)" },
                    "input": { "type": "string", "description": "Text to write to stdin" },
                    "append_newline": { "type": "boolean", "description": "Append a trailing newline (default true)" }
                }),
                &["id", "input"],
            ),
            risk: ToolRisk::Mutating,
            category: "execution".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let id = req_str(&args, "bg_send_input", "id")?;
        let mut input = req_str(&args, "bg_send_input", "input")?;
        if opt_bool(&args, "append_newline", true) && !input.ends_with('\n') {
            input.push('\n');
        }
        match self.manager.send_input(&id, &input).await {
            Ok(()) => Ok(ToolOutput::ok(format!(
                "Sent {} bytes to {id}.",
                input.len()
            ))),
            Err(e) => Ok(ToolOutput::error(format!("bg_send_input: {e}"))),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BgKillTool {
    manager: BackgroundTaskManager,
}

impl BgKillTool {
    pub fn new(manager: BackgroundTaskManager) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl ToolTrait for BgKillTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bg_kill".to_string(),
            description:
                "Terminate a running backgrounded shell command and its entire OS process group."
                    .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "id": { "type": "string", "description": "Background task id (e.g. bg-1)" }
                }),
                &["id"],
            ),
            risk: ToolRisk::Mutating,
            category: "execution".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let id = req_str(&args, "bg_kill", "id")?;
        match self.manager.kill(&id) {
            Ok(summary) => Ok(ToolOutput::ok(format!(
                "Killed {} (status: {}).",
                summary.id,
                summary.status.as_str()
            ))
            .with_metadata(serde_json::json!({ "task": summary }))),
            Err(e) => Ok(ToolOutput::error(format!("bg_kill: {e}"))),
        }
    }
}
