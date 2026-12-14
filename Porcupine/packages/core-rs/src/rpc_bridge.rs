use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;

#[derive(Debug, Clone, Serialize)]
pub struct RpcPromptCommand {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub message: String,
}

#[derive(Debug, Clone)]
pub enum RpcEvent {
    Ready,
    TextDelta(String),
    ToolStart { name: String },
    ToolEnd { name: String, is_error: bool },
    TurnEnd,
    Error(String),
    Exited,
}

#[derive(Debug, Deserialize)]
struct RawRpcEvent {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(rename = "assistantMessageEvent")]
    assistant_message_event: Option<Value>,
    #[serde(rename = "toolName")]
    tool_name: Option<String>,
    #[serde(rename = "isError")]
    is_error: Option<bool>,
    error: Option<String>,
    success: Option<bool>,
}

/// Bridges the Rust-first CLI/TUI directly to Porcupine's TypeScript runtime (`--mode rpc`)
/// over line-delimited JSON-RPC on stdin/stdout. Rust owns instant boot, input, rendering,
/// and fast local FS tools; TypeScript provides LLM providers, MCP servers, and JS/TS extensions.
pub struct TsRpcBridge {
    child: Child,
    stdin: ChildStdin,
    pub events: Receiver<RpcEvent>,
    next_id: u64,
}

impl TsRpcBridge {
    pub fn spawn(cli_js_path: Option<PathBuf>, cwd: &str) -> Result<Self, String> {
        let mut cmd = if let Some(cli_js) = cli_js_path {
            let mut c = Command::new("node");
            c.arg(cli_js);
            c
        } else {
            Command::new("porcupine")
        };

        cmd.arg("--mode")
            .arg("rpc")
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn Porcupine TS RPC runtime: {e}"))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed to open RPC stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to open RPC stdout".to_string())?;

        let (tx, rx) = mpsc::channel();
        let _ = tx.send(RpcEvent::Ready);

        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(raw) => {
                        if let Some(ev) = parse_rpc_line(&raw) {
                            if tx.send(ev).is_err() {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.send(RpcEvent::Exited);
        });

        Ok(Self {
            child,
            stdin,
            events: rx,
            next_id: 1,
        })
    }

    pub fn send_prompt(&mut self, message: String) -> Result<(), String> {
        let id = format!("rs-{}", self.next_id);
        self.next_id += 1;
        let payload = RpcPromptCommand {
            id,
            kind: "prompt",
            message,
        };
        let mut line =
            serde_json::to_string(&payload).map_err(|e| format!("RPC serialize error: {e}"))?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("RPC write error: {e}"))
    }

    pub fn shutdown(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for TsRpcBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn parse_rpc_line(line: &str) -> Option<RpcEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() || !trimmed.starts_with('{') {
        return None;
    }
    let parsed: RawRpcEvent = serde_json::from_str(trimmed).ok()?;
    match parsed.kind.as_deref()? {
        "message_update" => {
            let ev = parsed.assistant_message_event?;
            if ev.get("type")?.as_str()? == "text_delta" {
                let delta = ev.get("delta")?.as_str()?.to_string();
                return Some(RpcEvent::TextDelta(delta));
            }
            None
        }
        "tool_execution_start" => Some(RpcEvent::ToolStart {
            name: parsed.tool_name.unwrap_or_else(|| "tool".to_string()),
        }),
        "tool_execution_end" => Some(RpcEvent::ToolEnd {
            name: parsed.tool_name.unwrap_or_else(|| "tool".to_string()),
            is_error: parsed.is_error.unwrap_or(false),
        }),
        "agent_end" => Some(RpcEvent::TurnEnd),
        "response" => {
            if parsed.success == Some(false) {
                return Some(RpcEvent::Error(
                    parsed.error.unwrap_or_else(|| "RPC command failed".to_string()),
                ));
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_text_delta_and_tool_events() {
        let delta = r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"hello"}}"#;
        match parse_rpc_line(delta) {
            Some(RpcEvent::TextDelta(s)) => assert_eq!(s, "hello"),
            other => panic!("unexpected event: {other:?}"),
        }

        let tool = r#"{"type":"tool_execution_start","toolName":"grep"}"#;
        match parse_rpc_line(tool) {
            Some(RpcEvent::ToolStart { name }) => assert_eq!(name, "grep"),
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
