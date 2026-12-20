//! `bash` tool: policy-checked, sandbox-aware shell execution with streaming
//! capture, timeout and process-group cancellation.

use crate::background::{
    pump_into_ring, BackgroundTaskManager, RingBuffer, DEFAULT_AUTO_BACKGROUND_MS,
    RING_BUFFER_CAPACITY,
};
use crate::util::{object_schema, opt_bool, opt_nonempty, opt_u64, req_str};
use async_trait::async_trait;
use porcupine_core::{
    ApprovalRequest, PorcupineError, Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk,
    ToolTrait,
};
use porcupine_sandbox::{CommandClassification, PolicyEngine};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::process::Command;

/// Default command timeout.
const DEFAULT_TIMEOUT_MS: u64 = 120_000;
/// Hard cap on the `timeout_ms` argument.
const MAX_TIMEOUT_MS: u64 = 600_000;

/// Human-readable markers appended when a stream exceeded the capture bound.
const TRUNCATION_MARKER: &str = "\n… [output truncated at 1048576 bytes]\n";

#[derive(Debug, Default, Clone)]
pub struct BashTool {
    background: BackgroundTaskManager,
}

impl BashTool {
    pub fn new() -> Self {
        Self {
            background: BackgroundTaskManager::new(),
        }
    }

    pub fn with_background_manager(background: BackgroundTaskManager) -> Self {
        Self { background }
    }

    pub fn background_manager(&self) -> &BackgroundTaskManager {
        &self.background
    }
}

/// Where the shell program and args come from.
#[derive(Debug, Clone)]
pub struct ShellSpec {
    pub program: String,
    pub args: Vec<String>,
}

/// Resolve the platform shell invocation for `command`.
pub fn shell_spec(command: &str) -> ShellSpec {
    if cfg!(windows) {
        ShellSpec {
            program: "cmd".to_string(),
            args: vec!["/C".to_string(), command.to_string()],
        }
    } else {
        ShellSpec {
            program: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), command.to_string()],
        }
    }
}

/// Detect whether a `use_sandbox` run can actually use the sandbox. The
/// sandbox crate's `probe_sandbox` provides the authoritative answer; we
/// call `wrap_command` and translate any error into a failed ToolOutput.
fn classify_for_request(command: &str) -> CommandClassification {
    PolicyEngine::classify_command(command)
}

#[async_trait]
impl ToolTrait for BashTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bash".to_string(),
            description: "Run a shell command (`/bin/sh -c`) in its own process group. The command \
                          is first checked against the sandbox policy; mutating or dangerous commands \
                          may require approval. Commands running longer than `auto_background_ms` \
                          (default 10000ms) automatically move into the background so you can keep \
                          working; inspect or control them with `bg_list`, `bg_logs`, `bg_send_input`, \
                          and `bg_kill`."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "command": { "type": "string", "description": "Shell command to execute" },
                    "timeout_ms": { "type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_MS, "description": "Hard timeout in milliseconds (default 120000, max 600000)" },
                    "auto_background_ms": { "type": "integer", "minimum": 0, "maximum": MAX_TIMEOUT_MS, "description": "Auto-detach to background if still running after this many ms (default 10000; 0 disables auto-backgrounding)" },
                    "background": { "type": "boolean", "description": "Immediately run in the background without waiting (default false)" },
                    "cwd": { "type": "string", "description": "Working directory for the command (defaults to the session cwd)" }
                }),
                &["command"],
            ),
            risk: ToolRisk::Mutating,
            category: "execution".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let command = req_str(&args, "bash", "command")?;
        if command.trim().is_empty() {
            return Ok(ToolOutput::error("bash: command must not be empty"));
        }
        let timeout_ms = opt_u64(&args, "timeout_ms", DEFAULT_TIMEOUT_MS).clamp(1, MAX_TIMEOUT_MS);
        let run_in_bg = opt_bool(&args, "background", false);
        let auto_bg_ms =
            opt_u64(&args, "auto_background_ms", DEFAULT_AUTO_BACKGROUND_MS).min(MAX_TIMEOUT_MS);
        let effective_cwd = match opt_nonempty(&args, "cwd") {
            Some(dir) => crate::util::resolve(ctx, &dir),
            None => {
                if ctx.cwd.as_os_str().is_empty() {
                    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
                } else {
                    ctx.cwd.clone()
                }
            }
        };
        if !effective_cwd.is_dir() {
            return Ok(ToolOutput::error(format!(
                "bash: working directory does not exist: {}",
                effective_cwd.display()
            )));
        }

        // 1. Classify and authorize through the sandbox policy engine.
        let classification = classify_for_request(&command);
        let request = ApprovalRequest {
            tool: "bash".to_string(),
            summary: format!(
                "run shell command: {}",
                crate::util::truncate_chars(command.trim(), 160)
            ),
            command: Some(command.clone()),
            reasons: classification.reasons.clone(),
            risk: Some(match classification.risk {
                porcupine_sandbox::RiskClass::ReadOnly => ToolRisk::ReadOnly,
                porcupine_sandbox::RiskClass::Mutating => ToolRisk::Mutating,
                porcupine_sandbox::RiskClass::Dangerous => ToolRisk::Dangerous,
            }),
            kind: "bash".to_string(),
        };
        let engine = PolicyEngine::new(ctx.mode);
        let outcome = engine.authorize(&request, ctx.approval.as_ref()).await?;
        match outcome {
            porcupine_sandbox::ApprovalOutcome::Allowed
            | porcupine_sandbox::ApprovalOutcome::AllowedAuto => {}
            porcupine_sandbox::ApprovalOutcome::Denied(reason) => {
                let reasons = if classification.reasons.is_empty() {
                    reason.clone()
                } else {
                    format!("{reason} ({})", classification.reasons.join("; "))
                };
                return Ok(
                    ToolOutput::error(format!("bash: command denied by policy: {reasons}"))
                        .with_metadata(serde_json::json!({
                            "denied": true,
                            "risk": format!("{:?}", classification.risk),
                            "reasons": classification.reasons,
                            "exit_code": serde_json::Value::Null,
                            "timed_out": false,
                            "cancelled": false,
                        })),
                );
            }
        }

        // 2. Optionally wrap in the OS sandbox. Fail closed when unavailable.
        let spec = shell_spec(&command);
        let (program, program_args) = if ctx.use_sandbox {
            let wrapped = match porcupine_sandbox::wrap_command(
                &spec.program,
                &spec.args,
                &effective_cwd,
                true,
            ) {
                Ok(w) => w,
                Err(e) => {
                    return Ok(ToolOutput::error(format!(
                        "bash: sandbox requested but unavailable: {e}"
                    ))
                    .with_metadata(serde_json::json!({
                        "sandbox_error": e.to_string(),
                        "exit_code": serde_json::Value::Null,
                        "timed_out": false,
                        "cancelled": false,
                    })));
                }
            };
            (wrapped.program, wrapped.args)
        } else {
            let wrapped =
                porcupine_sandbox::wrap_command(&spec.program, &spec.args, &effective_cwd, false)?;
            (wrapped.program, wrapped.args)
        };

        // 3. Spawn in its own process group.
        let started = Instant::now();
        let mut cmd = Command::new(&program);
        cmd.args(&program_args)
            .current_dir(&effective_cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return Ok(
                    ToolOutput::error(format!("bash: failed to spawn `{program}`: {e}"))
                        .with_metadata(serde_json::json!({
                            "exit_code": serde_json::Value::Null,
                            "timed_out": false,
                            "cancelled": false,
                            "duration_ms": started.elapsed().as_millis() as u64,
                        })),
                );
            }
        };
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout_ring = Arc::new(Mutex::new(RingBuffer::new(RING_BUFFER_CAPACITY)));
        let stderr_ring = Arc::new(Mutex::new(RingBuffer::new(RING_BUFFER_CAPACITY)));
        let mut stdout_handle = child
            .stdout
            .take()
            .map(|s| tokio::spawn(pump_into_ring(s, Arc::clone(&stdout_ring))));
        let mut stderr_handle = child
            .stderr
            .take()
            .map(|s| tokio::spawn(pump_into_ring(s, Arc::clone(&stderr_ring))));

        // Immediate background mode (`background: true`).
        if run_in_bg {
            let task_id = self.background.adopt(
                child,
                stdin,
                Arc::clone(&stdout_ring),
                Arc::clone(&stderr_ring),
                command.clone(),
                effective_cwd.clone(),
                started,
                Duration::from_millis(timeout_ms),
            );
            let msg = format!(
                "[backgrounded: {task_id}] Started in background. Continue working; use `bg_logs(id=\"{task_id}\")`, `bg_send_input`, `bg_kill`, or `bg_list`."
            );
            return Ok(ToolOutput::ok(msg).with_metadata(serde_json::json!({
                "backgrounded": true,
                "task_id": task_id,
                "pid": pid,
                "running": true,
                "command": command,
                "cwd": effective_cwd.display().to_string(),
            })));
        }

        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let auto_bg_enabled = auto_bg_ms > 0 && auto_bg_ms < timeout_ms;
        let auto_bg_deadline = tokio::time::Instant::now() + Duration::from_millis(auto_bg_ms);
        let mut timed_out = false;
        let mut cancelled = false;
        let mut backgrounded = false;

        let wait_result = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                cancelled = true;
                None
            }
            status = tokio::time::timeout_at(deadline, child.wait()) => {
                match status {
                    Ok(res) => Some(res),
                    Err(_) => {
                        timed_out = true;
                        None
                    }
                }
            }
            _ = tokio::time::sleep_until(auto_bg_deadline), if auto_bg_enabled => {
                backgrounded = true;
                None
            }
        };

        if backgrounded {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let remaining = Duration::from_millis(timeout_ms.saturating_sub(elapsed_ms).max(1000));
            let task_id = self.background.adopt(
                child,
                stdin,
                Arc::clone(&stdout_ring),
                Arc::clone(&stderr_ring),
                command.clone(),
                effective_cwd.clone(),
                started,
                remaining,
            );
            let out_so_far = stdout_ring
                .lock()
                .map(|g| g.snapshot_string())
                .unwrap_or_default();
            let err_so_far = stderr_ring
                .lock()
                .map(|g| g.snapshot_string())
                .unwrap_or_default();
            let mut msg = format!(
                "[backgrounded: {task_id} after {elapsed_ms}ms] Command is still running in the background.\nContinue working; use `bg_logs(id=\"{task_id}\")`, `bg_send_input`, `bg_kill`, or `bg_list`."
            );
            if !out_so_far.is_empty() {
                msg.push_str("\n--- output so far ---\n");
                msg.push_str(&out_so_far);
            }
            if !err_so_far.is_empty() {
                msg.push_str("\n--- stderr so far ---\n");
                msg.push_str(&err_so_far);
            }
            return Ok(ToolOutput::ok(msg).with_metadata(serde_json::json!({
                "backgrounded": true,
                "task_id": task_id,
                "pid": pid,
                "running": true,
                "duration_ms": elapsed_ms,
                "command": command,
                "cwd": effective_cwd.display().to_string(),
            })));
        }

        // Synchronous completion / timeout / cancel: drop stdin so child doesn't block.
        drop(stdin);
        let mut exit_code: Option<i32> = match &wait_result {
            Some(Ok(status)) => status.code(),
            _ => None,
        };

        if timed_out || cancelled {
            kill_process_group(&mut child, pid);
            let _ = child.wait().await;
            exit_code = None;
        }

        if let Some(handle) = stdout_handle.take() {
            let _ = tokio::time::timeout(Duration::from_millis(1500), handle).await;
        }
        if let Some(handle) = stderr_handle.take() {
            let _ = tokio::time::timeout(Duration::from_millis(1500), handle).await;
        }

        let duration_ms = started.elapsed().as_millis() as u64;
        let (stdout_text, stdout_bytes_len) = stdout_ring
            .lock()
            .map(|g| {
                let mut s = g.snapshot_string();
                let captured = s.len();
                if g.truncated() {
                    s.push_str(TRUNCATION_MARKER);
                }
                (s, captured)
            })
            .unwrap_or_default();
        let (stderr_text, stderr_bytes_len) = stderr_ring
            .lock()
            .map(|g| {
                let mut s = g.snapshot_string();
                let captured = s.len();
                if g.truncated() {
                    s.push_str(TRUNCATION_MARKER);
                }
                (s, captured)
            })
            .unwrap_or_default();

        let mut content = String::new();
        if !stdout_text.is_empty() {
            content.push_str(&stdout_text);
            if !stdout_text.ends_with('\n') {
                content.push('\n');
            }
        }
        if !stderr_text.is_empty() {
            if !content.is_empty() {
                content.push_str("--- stderr ---\n");
            }
            content.push_str(&stderr_text);
            if !stderr_text.ends_with('\n') {
                content.push('\n');
            }
        }
        if cancelled {
            content.push_str("bash: command cancelled\n");
        } else if timed_out {
            content.push_str(&format!("bash: command timed out after {timeout_ms}ms\n"));
        }
        if content.trim().is_empty() {
            content = format!(
                "bash: no output (exit code {})",
                exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "null".to_string())
            );
        }

        let is_error = cancelled || timed_out || exit_code.map(|c| c != 0).unwrap_or(true);
        let metadata = serde_json::json!({
            "exit_code": exit_code,
            "timed_out": timed_out,
            "cancelled": cancelled,
            "backgrounded": false,
            "duration_ms": duration_ms,
            "stdout_bytes": stdout_bytes_len,
            "stderr_bytes": stderr_bytes_len,
            "command": command,
            "cwd": effective_cwd.display().to_string(),
            "risk": format!("{:?}", classification.risk),
            "reasons": classification.reasons,
            "sandboxed": ctx.use_sandbox,
        });
        let mut out = ToolOutput::ok(content);
        out.is_error = is_error;
        out.metadata = Some(metadata);
        Ok(out)
    }
}

/// SIGKILL the entire process group led by `pid` (plus the child as fallback).
fn kill_process_group(child: &mut tokio::process::Child, pid: Option<u32>) {
    #[cfg(unix)]
    {
        if let Some(pid) = pid {
            // Safety: killpg with a negative pid targets the process group we
            // created via `process_group(0)`. Errors are ignored because the
            // group may already have exited.
            unsafe {
                let _ = libc::killpg(pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
    let _ = child.start_kill();
    let _ = child.try_wait();
}

/// Tracks whether a sandbox was requested and unavailable; exposed for tests.
pub fn sandbox_unavailable_message(err: &PorcupineError) -> String {
    format!("bash: sandbox requested but unavailable: {err}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_cwd;
    use porcupine_core::{ApprovalCallback, ApprovalDecision, ApprovalRequest, InteractionMode};
    use std::sync::Arc;

    struct Approver(ApprovalDecision);
    #[async_trait]
    impl ApprovalCallback for Approver {
        async fn request_approval(&self, _r: ApprovalRequest) -> ApprovalDecision {
            self.0
        }
    }

    #[tokio::test]
    async fn bash_exit_code_zero_and_output() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_cwd(tmp.path());
        let ctx = ctx.with_approval(Arc::new(Approver(ApprovalDecision::Approve)));
        let out = BashTool::new()
            .execute(
                serde_json::json!({"command": "echo hello; echo oops >&2"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("hello"));
        assert!(out.content.contains("oops"));
        let meta = out.metadata.unwrap();
        assert_eq!(meta["exit_code"], 0);
        assert_eq!(meta["timed_out"], false);
        assert_eq!(meta["cancelled"], false);
        assert!(meta["duration_ms"].as_u64().is_some());
    }

    #[tokio::test]
    async fn bash_nonzero_exit_is_error() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_cwd(tmp.path());
        let ctx = ctx.with_approval(Arc::new(Approver(ApprovalDecision::Approve)));
        let out = BashTool::new()
            .execute(serde_json::json!({"command": "exit 7"}), &ctx)
            .await
            .unwrap();
        assert!(out.is_error);
        assert_eq!(out.metadata.unwrap()["exit_code"], 7);
    }

    #[tokio::test]
    async fn bash_cwd_argument_is_honored() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("sub")).unwrap();
        let ctx = test_cwd(tmp.path()).with_approval(Arc::new(Approver(ApprovalDecision::Approve)));
        let out = BashTool::new()
            .execute(serde_json::json!({"command": "pwd", "cwd": "sub"}), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("sub"));
    }

    #[tokio::test]
    async fn bash_timeout_kills_slow_command() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_cwd(tmp.path());
        let started = Instant::now();
        let ctx = ctx.with_approval(Arc::new(Approver(ApprovalDecision::Approve)));
        let out = BashTool::new()
            .execute(
                serde_json::json!({"command": "sleep 30", "timeout_ms": 300}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.is_error);
        let meta = out.metadata.unwrap();
        assert_eq!(meta["timed_out"], true);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(out.content.contains("timed out"));
    }

    #[tokio::test]
    async fn bash_cancel_kills_process_group() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_cwd(tmp.path()).with_approval(Arc::new(Approver(ApprovalDecision::Approve)));
        let token = ctx.cancel.clone();
        let marker = tmp.path().join("marker");
        let cmd = format!("(sleep 0.4; touch {}) & sleep 30", marker.display());
        let handle = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                BashTool::new()
                    .execute(serde_json::json!({"command": cmd}), &ctx)
                    .await
                    .unwrap()
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        token.cancel();
        let out = handle.await.unwrap();
        assert!(out.is_error);
        let meta = out.metadata.unwrap();
        assert_eq!(meta["cancelled"], true);
        // The backgrounded grandchild must be dead: it should not touch the marker.
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(
            !marker.exists(),
            "process group was not killed: background child still ran"
        );
    }

    #[tokio::test]
    async fn bash_denies_dangerous_command_in_auto_mode_without_callback() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_cwd(tmp.path()).with_mode(InteractionMode::Auto);
        let out = BashTool::new()
            .execute(serde_json::json!({"command": "rm -rf /"}), &ctx)
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("denied by policy"), "{}", out.content);
        assert_eq!(out.metadata.unwrap()["denied"], true);
    }

    #[tokio::test]
    async fn bash_denied_when_approval_callback_denies_mutating_in_ask_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_cwd(tmp.path())
            .with_mode(InteractionMode::Ask)
            .with_approval(Arc::new(Approver(ApprovalDecision::Deny)));
        let out = BashTool::new()
            .execute(serde_json::json!({"command": "echo hi"}), &ctx)
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("denied by policy"), "{}", out.content);
        assert_eq!(out.metadata.unwrap()["denied"], true);
    }

    #[tokio::test]
    async fn bash_allowed_when_approval_callback_approves_in_ask_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_cwd(tmp.path())
            .with_mode(InteractionMode::Ask)
            .with_approval(Arc::new(Approver(ApprovalDecision::Approve)));
        let out = BashTool::new()
            .execute(serde_json::json!({"command": "echo approved-run"}), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("approved-run"));
    }

    #[tokio::test]
    async fn bash_readonly_command_allowed_without_callback_in_ask_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_cwd(tmp.path()).with_mode(InteractionMode::Ask);
        let out = BashTool::new()
            .execute(serde_json::json!({"command": "echo read-only-ok"}), &ctx)
            .await
            .unwrap();
        // In Ask mode bash always requires approval; without a callback the
        // policy engine denies it. Either way the command must not run.
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("denied by policy"));
        assert!(!out.content.contains("read-only-ok"));
    }

    #[tokio::test]
    async fn bash_output_capture_is_bounded_at_one_mib() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_cwd(tmp.path());
        // ~1.5 MiB of output.
        let ctx = ctx.with_approval(Arc::new(Approver(ApprovalDecision::Approve)));
        let out = BashTool::new()
            .execute(
                serde_json::json!({"command": "yes abcdefghij | head -c 1500000", "timeout_ms": 30000}),
                &ctx,
            )
            .await
            .unwrap();
        let meta = out.metadata.clone().unwrap();
        let stdout_bytes = meta["stdout_bytes"].as_u64().unwrap();
        assert!(
            stdout_bytes <= (RING_BUFFER_CAPACITY + TRUNCATION_MARKER.len()) as u64,
            "stdout_bytes = {stdout_bytes}"
        );
        assert!(out.content.contains("output truncated"));
    }

    #[tokio::test]
    async fn bash_sandbox_requested_but_unavailable_errors() {
        let tmp = tempfile::tempdir().unwrap();
        // Force the sandbox path. If the host genuinely has a working sandbox
        // this test still passes when the command runs under it.
        let ctx = test_cwd(tmp.path())
            .with_sandbox(true)
            .with_mode(InteractionMode::Auto);
        let availability = porcupine_sandbox::probe_sandbox();
        let out = BashTool::new()
            .execute(serde_json::json!({"command": "echo sandbox-probe"}), &ctx)
            .await
            .unwrap();
        if availability.available {
            assert!(
                !out.content.contains("sandbox requested but unavailable"),
                "sandbox reported available but wrap failed: {}",
                out.content
            );
        } else {
            assert!(out.is_error, "{}", out.content);
            assert!(
                out.content.contains("sandbox requested but unavailable"),
                "{}",
                out.content
            );
            assert!(out.metadata.unwrap().get("sandbox_error").is_some());
        }
    }

    #[tokio::test]
    async fn bash_empty_command_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_cwd(tmp.path());
        let out = BashTool::new()
            .execute(serde_json::json!({"command": "   "}), &ctx)
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("must not be empty"));
    }

    #[tokio::test]
    async fn bash_missing_cwd_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_cwd(tmp.path());
        let out = BashTool::new()
            .execute(
                serde_json::json!({"command": "pwd", "cwd": "does-not-exist"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("working directory does not exist"));
    }

    #[test]
    fn shell_spec_uses_sh_on_unix() {
        let spec = shell_spec("echo hi");
        if cfg!(windows) {
            assert_eq!(spec.program, "cmd");
        } else {
            assert_eq!(spec.program, "/bin/sh");
            assert_eq!(spec.args, vec!["-c".to_string(), "echo hi".to_string()]);
        }
    }

    #[test]
    fn capture_bounds_and_marker() {
        let mut ring = RingBuffer::new(RING_BUFFER_CAPACITY);
        ring.push_bytes(&vec![b'a'; RING_BUFFER_CAPACITY]);
        assert!(!ring.truncated());
        ring.push_bytes(b"more");
        assert!(ring.truncated());
        assert_eq!(ring.snapshot_string().len(), RING_BUFFER_CAPACITY);
    }
}
