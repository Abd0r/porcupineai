use crate::message::{ContentBlock, Message, Role};
use crate::model::{Model, ThinkingLevel};
use crate::stream::{StreamEvent, Usage};
use crate::tool::ToolDefinition;
use crate::{PorcupineError, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

/// Normalized model request independent of wire protocol.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionRequest {
    pub model: Model,
    #[serde(default)]
    pub system: Option<String>,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
    /// Max output tokens for this request.
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub thinking_level: ThinkingLevel,
    /// Active session id; used for provider attribution (OpenCode Go).
    #[serde(default)]
    pub session_id: Option<String>,
    /// Attach prompt-cache breakpoints where the wire protocol supports it.
    #[serde(default = "default_true")]
    pub cache_breakpoints: bool,
}

fn default_true() -> bool {
    true
}

/// Streaming provider contract implemented by `porcupine-ai`.
///
/// `stream` returns once the transport is established; protocol errors that
/// occur mid-stream arrive as [`StreamEvent::Error`] on the receiver. The
/// sender task ends after `Done` or `Error`.
#[async_trait]
pub trait Provider: Send + Sync {
    async fn stream(&self, request: CompletionRequest) -> Result<mpsc::Receiver<StreamEvent>>;

    fn name(&self) -> &str {
        "provider"
    }

    /// Whether this provider can serve the given model (default: yes).
    fn supports_model(&self, _model: &Model) -> bool {
        true
    }
}

/// Result of draining a provider stream into one assistant message.
#[derive(Debug, Clone)]
pub struct CollectedStream {
    pub message: Message,
    pub usage: Usage,
    pub stop_reason: String,
    pub saw_done: bool,
}

/// Drain a stream receiver, assembling text/thinking blocks and tool calls.
/// Returns the first `Error` event as `Err`.
pub async fn collect_stream(rx: &mut mpsc::Receiver<StreamEvent>) -> Result<CollectedStream> {
    let mut text = String::new();
    let mut thinking = String::new();
    let mut thinking_signature: Option<String> = None;
    let mut tool_calls: Vec<(String, String, String)> = Vec::new(); // id, name, args json
    let mut usage = Usage::default();
    let mut stop_reason = String::new();
    let mut saw_done = false;

    while let Some(ev) = rx.recv().await {
        match ev {
            StreamEvent::TextDelta { delta } => text.push_str(&delta),
            StreamEvent::ThinkingDelta { delta } => thinking.push_str(&delta),
            StreamEvent::ToolCallStart { id, name } => {
                tool_calls.push((id, name, String::new()));
            }
            StreamEvent::ToolCallDelta { id, delta } => {
                if let Some(tc) = tool_calls.iter_mut().find(|(tid, _, _)| *tid == id) {
                    tc.2.push_str(&delta);
                } else if let Some(tc) = tool_calls.last_mut() {
                    tc.2.push_str(&delta);
                }
            }
            StreamEvent::ToolCallEnd {
                id,
                name,
                arguments,
            } => {
                let args_text =
                    serde_json::to_string(&arguments).unwrap_or_else(|_| "{}".to_string());
                if let Some(tc) = tool_calls.iter_mut().find(|(tid, _, _)| *tid == id) {
                    tc.1 = name;
                    tc.2 = args_text;
                } else {
                    tool_calls.push((id, name, args_text));
                }
            }
            StreamEvent::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
            } => {
                usage = Usage::from_parts(
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                );
            }
            StreamEvent::Done { stop_reason: sr } => {
                stop_reason = sr;
                saw_done = true;
            }
            StreamEvent::Error { message, retryable } => {
                let err = PorcupineError::Provider {
                    provider: "stream".to_string(),
                    message,
                    status: None,
                    retryable,
                };
                return Err(err);
            }
        }
    }

    let mut content = Vec::new();
    if !thinking.is_empty() {
        content.push(ContentBlock::Thinking {
            thinking,
            signature: thinking_signature.take(),
            redacted: None,
        });
    }
    if !text.is_empty() {
        content.push(ContentBlock::text(text));
    }
    for (id, name, args_str) in tool_calls {
        let arguments = if args_str.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(&args_str)
                .unwrap_or_else(|_| serde_json::json!({ "_raw": args_str }))
        };
        content.push(ContentBlock::tool_call(id, name, arguments));
    }

    Ok(CollectedStream {
        message: Message::new(Role::Assistant, content),
        usage,
        stop_reason,
        saw_done,
    })
}
