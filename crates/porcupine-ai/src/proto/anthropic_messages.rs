//! Anthropic Messages API (`POST {base}/v1/messages`).
//!
//! Supports prompt-caching breakpoints (`cache_control: {"type":"ephemeral"}`
//! on the last system block, the last message block and, when the model
//! supports it, the last tool), extended thinking (`{"type":"enabled",
//! "budget_tokens":N}`) and adaptive thinking (`{"type":"adaptive"}` plus
//! `output_config.effort`) for `compat.forceAdaptiveThinking` models.

use crate::proto::{
    arguments_to_json, compat_bool, force_adaptive_thinking, joined_text, ReasoningHint, RoundF32,
    StreamParser,
};
use crate::sse::SseEvent;
use porcupine_core::{CompletionRequest, ContentBlock, Message, Role, StreamEvent, ThinkingLevel};
use serde_json::{json, Map, Value};

/// `anthropic-version` header value.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Minimum thinking budget, per the API docs.
pub const MIN_THINKING_BUDGET: u64 = 1024;
/// Reserve this many tokens for the visible answer alongside a thinking budget.
pub const ANSWER_RESERVE: u64 = 1024;

/// Thinking configuration resolved for a request.
#[derive(Debug, Clone, PartialEq)]
pub enum ThinkingConfig {
    /// `{"type":"enabled","budget_tokens":N}`
    Budget { budget_tokens: u64 },
    /// `{"type":"adaptive"}` (+ optional effort)
    Adaptive { effort: Option<String> },
    /// `{"type":"disabled"}`
    Disabled,
    /// Omit the field entirely.
    Omitted,
}

/// Resolve the `thinking` field for a request.
///
/// * `thinking_level == Off`: `disabled` unless the catalog maps `off` to
///   `null` (the model cannot stop thinking, so we omit the field).
/// * enabled + adaptive model: `adaptive` with an effort level.
/// * enabled + budget model: `enabled` with a clamped token budget.
pub fn resolve_thinking(req: &CompletionRequest) -> ThinkingConfig {
    if !req.model.reasoning {
        return ThinkingConfig::Omitted;
    }
    let hint = ReasoningHint::from_request(req);
    if !hint.enabled() {
        return if hint.off_disabled {
            ThinkingConfig::Omitted
        } else {
            ThinkingConfig::Disabled
        };
    }
    // `compat.forceAdaptiveThinking` forces `{"type":"adaptive"}` plus
    // `output_config.effort` regardless of the model id (see the comment on
    // `AnthropicMessagesCompat.forceAdaptiveThinking`).
    if force_adaptive_thinking(&req.model.compat) || hint.adaptive {
        return ThinkingConfig::Adaptive {
            effort: hint.effort(),
        };
    }
    let budget = thinking_budget(req.thinking_level, effective_max_tokens(req));
    ThinkingConfig::Budget {
        budget_tokens: budget,
    }
}

/// Requested output budget: explicit `max_tokens` (clamped to model_max) or the model default.
pub fn effective_max_tokens(req: &CompletionRequest) -> u64 {
    let model_max = req.model.effective_max_tokens();
    match req.max_tokens {
        Some(t) if t > 0 => t.min(model_max),
        _ => model_max,
    }
}

/// Smallest budget the API accepts for extended thinking.
pub const MIN_VALID_THINKING_BUDGET: u64 = 1024;

/// Thinking budget for a request.
///
/// The API requires `budget_tokens < max_tokens` and `budget_tokens >= 1024`.
/// When the output cap leaves less than a valid budget, `max_tokens` is raised
/// so thinking can still be enabled at the minimum budget.
pub fn thinking_budget(level: ThinkingLevel, max_tokens: u64) -> u64 {
    let wanted = level
        .token_budget()
        .unwrap_or(MIN_THINKING_BUDGET)
        .max(MIN_VALID_THINKING_BUDGET);
    let ceiling = max_tokens.saturating_sub(ANSWER_RESERVE);
    if ceiling >= MIN_VALID_THINKING_BUDGET {
        wanted.min(ceiling)
    } else {
        MIN_VALID_THINKING_BUDGET
    }
}

/// The output cap that must be sent so `thinking_budget` is valid.
pub fn max_tokens_for_thinking(max_tokens: u64, budget: u64) -> u64 {
    max_tokens.max(budget.saturating_add(ANSWER_RESERVE))
}

fn cache_control_for(req: &CompletionRequest) -> Value {
    if req
        .model
        .compat
        .get("cacheTtl")
        .and_then(|v| v.as_str())
        == Some("1h")
    {
        json!({"type": "ephemeral", "ttl": "1h"})
    } else {
        json!({"type": "ephemeral"})
    }
}

/// Attach `cache_control` to the last content block of an Anthropic message,
/// converting plain-string `content` into a 1-element text block array so
/// plain-text user turns are actually cached.
fn attach_cache_control_to_message(msg: &mut Value, cc: Value) -> bool {
    let Some(content) = msg.get_mut("content") else {
        return false;
    };
    if let Some(text) = content.as_str() {
        if text.is_empty() {
            return false;
        }
        *content = json!([{"type": "text", "text": text, "cache_control": cc}]);
        return true;
    }
    if let Some(arr) = content.as_array_mut() {
        for block in arr.iter_mut().rev() {
            if let Some(obj) = block.as_object_mut() {
                let kind = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if kind == "thinking" || kind == "redacted_thinking" {
                    continue;
                }
                obj.insert("cache_control".into(), cc);
                return true;
            }
        }
    }
    false
}

/// Build the request body.
pub fn build_body(req: &CompletionRequest) -> Value {
    let mut body = Map::new();
    body.insert("model".into(), Value::String(req.model.id.clone()));

    let thinking = resolve_thinking(req);
    let thinking_enabled = !matches!(thinking, ThinkingConfig::Omitted | ThinkingConfig::Disabled);
    let max_tokens = match &thinking {
        ThinkingConfig::Budget { budget_tokens } => {
            max_tokens_for_thinking(effective_max_tokens(req), *budget_tokens)
        }
        _ => effective_max_tokens(req),
    };
    body.insert("max_tokens".into(), json!(max_tokens));
    body.insert("stream".into(), json!(true));

    // system: array of text blocks; cache breakpoint on the last block.
    if let Some(system) = req.system.as_ref().filter(|s| !s.trim().is_empty()) {
        let mut block = json!({"type": "text", "text": system});
        if req.cache_breakpoints {
            block["cache_control"] = cache_control_for(req);
        }
        body.insert("system".into(), json!([block]));
    }

    body.insert("messages".into(), json!(convert_messages(req)));

    if !req.tools.is_empty() {
        // Anthropic Messages API natively supports `cache_control` on the last tool;
        // default to `true` unless a model explicitly opts out.
        let supports_cache_on_tools =
            compat_bool(&req.model.compat, "supportsCacheControlOnTools", true);
        let strict = compat_bool(&req.model.compat, "supportsStrictTools", false);
        let last = req.tools.len() - 1;
        let tools: Vec<Value> = req
            .tools
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let params = if t.parameters.is_object() {
                    t.parameters.clone()
                } else {
                    json!({"type": "object", "properties": {}})
                };
                let schema = if strict {
                    let mut obj = params.as_object().cloned().unwrap_or_default();
                    obj.entry("type".to_string()).or_insert_with(|| json!("object"));
                    obj.entry("properties".to_string()).or_insert_with(|| json!({}));
                    obj.entry("additionalProperties".to_string()).or_insert_with(|| json!(false));
                    Value::Object(obj)
                } else {
                    json!({
                        "type": "object",
                        "properties": params.get("properties").cloned().unwrap_or_else(|| json!({})),
                        "required": params.get("required").cloned().unwrap_or_else(|| json!([])),
                    })
                };
                let mut tool = json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": schema,
                });
                if strict {
                    tool["strict"] = json!(true);
                }
                if supports_cache_on_tools && req.cache_breakpoints && i == last {
                    tool["cache_control"] = cache_control_for(req);
                }
                tool
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }

    // Temperature is incompatible with extended thinking.
    if let Some(t) = req.temperature {
        if !thinking_enabled {
            body.insert("temperature".into(), json!(t.round2()));
        }
    }

    match thinking {
        ThinkingConfig::Budget { budget_tokens } => {
            body.insert(
                "thinking".into(),
                json!({"type": "enabled", "budget_tokens": budget_tokens}),
            );
        }
        ThinkingConfig::Adaptive { effort } => {
            body.insert("thinking".into(), json!({"type": "adaptive"}));
            if let Some(effort) = effort {
                body.insert("output_config".into(), json!({"effort": effort}));
            }
        }
        ThinkingConfig::Disabled => {
            body.insert("thinking".into(), json!({"type": "disabled"}));
        }
        ThinkingConfig::Omitted => {}
    }

    Value::Object(body)
}

fn convert_messages(req: &CompletionRequest) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut i = 0;
    // Tool results are collected into a single user message, since consecutive
    // Tool-role messages must merge into one Anthropic `user` turn.
    let mut pending_tool_results: Vec<Value> = Vec::new();

    let flush_tool_results = |pending: &mut Vec<Value>, out: &mut Vec<Value>| {
        if !pending.is_empty() {
            out.push(json!({"role": "user", "content": std::mem::take(pending)}));
        }
    };

    while i < req.messages.len() {
        let msg = &req.messages[i];
        match msg.role {
            Role::System => {
                flush_tool_results(&mut pending_tool_results, &mut out);
                if let Some(text) = system_text(msg) {
                    // Anthropic only accepts system prompts at the top level; an
                    // in-band system message is folded into a user turn.
                    out.push(json!({"role": "user", "content": text}));
                }
            }
            Role::Tool => {
                for block in &msg.content {
                    if let ContentBlock::ToolResult {
                        tool_call_id,
                        content,
                        is_error,
                        ..
                    } = block
                    {
                        pending_tool_results.push(json!({
                            "type": "tool_result",
                            "tool_use_id": tool_call_id,
                            "content": content,
                            "is_error": is_error,
                        }));
                    }
                }
            }
            Role::User => {
                flush_tool_results(&mut pending_tool_results, &mut out);
                if let Some(content) = user_content(msg) {
                    out.push(json!({"role": "user", "content": content}));
                }
            }
            Role::Assistant => {
                flush_tool_results(&mut pending_tool_results, &mut out);
                let blocks = assistant_blocks(msg);
                if !blocks.is_empty() {
                    out.push(json!({"role": "assistant", "content": blocks}));
                }
            }
        }
        i += 1;
    }
    flush_tool_results(&mut pending_tool_results, &mut out);

    // Rolling 2-breakpoint conversation cache (penultimate + last message, staying within
    // Anthropic's 4-breakpoint limit alongside tools + system) and converting plain-string
    // user messages into block arrays so `cache_control` actually attaches.
    if req.cache_breakpoints && !out.is_empty() {
        let cc = cache_control_for(req);
        let len = out.len();
        if len >= 3 {
            attach_cache_control_to_message(&mut out[len - 2], cc.clone());
        }
        attach_cache_control_to_message(&mut out[len - 1], cc);
    }
    out
}

fn system_text(msg: &Message) -> Option<String> {
    let text = msg.text();
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

fn user_content(msg: &Message) -> Option<Value> {
    let has_images = msg
        .content
        .iter()
        .any(|b| matches!(b, ContentBlock::Image { .. }));
    if !has_images {
        let text = msg.text();
        if text.trim().is_empty() {
            return None;
        }
        return Some(Value::String(text));
    }
    let mut blocks = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Text { text } => {
                if !text.trim().is_empty() {
                    blocks.push(json!({"type": "text", "text": text}));
                }
            }
            ContentBlock::Image { mime_type, data } => {
                blocks.push(json!({
                    "type": "image",
                    "source": {"type": "base64", "media_type": mime_type, "data": data},
                }));
            }
            // A user turn may still contain tool results (e.g. the agent
            // stores them as Role::Tool, but keep this defensive path).
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } => {
                blocks.push(json!({
                    "type": "tool_result",
                    "tool_use_id": tool_call_id,
                    "content": content,
                    "is_error": is_error,
                }));
            }
            ContentBlock::Thinking { .. } | ContentBlock::ToolCall { .. } => {}
        }
    }
    if blocks.is_empty() {
        None
    } else {
        Some(Value::Array(blocks))
    }
}

fn assistant_blocks(msg: &Message) -> Vec<Value> {
    let mut blocks = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Text { text } => {
                if !text.trim().is_empty() {
                    blocks.push(json!({"type": "text", "text": text}));
                }
            }
            ContentBlock::Thinking {
                thinking,
                signature,
                redacted,
            } => {
                let has_signature = signature
                    .as_ref()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                if redacted == &Some(true) {
                    blocks.push(json!({
                        "type": "redacted_thinking",
                        "data": signature.clone().unwrap_or_default(),
                    }));
                    continue;
                }
                if thinking.trim().is_empty() && !has_signature {
                    continue;
                }
                if has_signature {
                    blocks.push(json!({
                        "type": "thinking",
                        "thinking": thinking,
                        "signature": signature.clone().unwrap_or_default(),
                    }));
                } else {
                    // Without a signature the API rejects the block; replay the
                    // text so the model keeps the context.
                    blocks.push(json!({"type": "text", "text": thinking}));
                }
            }
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
            } => {
                blocks.push(json!({
                    "type": "tool_use",
                    "id": id,
                    "name": name,
                    "input": arguments_to_json(arguments),
                }));
            }
            ContentBlock::ToolResult { .. } | ContentBlock::Image { .. } => {}
        }
    }
    blocks
}

/// Map an Anthropic `stop_reason` to a normalized stop reason.
pub fn map_stop_reason(reason: &str) -> String {
    match reason {
        "end_turn" | "pause_turn" | "stop_sequence" => "stop",
        "max_tokens" => "length",
        "tool_use" => "tool_use",
        "refusal" => "refusal",
        other => other,
    }
    .to_string()
}

/// Number of uncached input tokens.
///
/// In the Anthropic Messages API, `usage.input_tokens` is *already* strictly
/// the uncached input tokens after the last cache breakpoint (total prompt =
/// `input_tokens + cache_read_input_tokens + cache_creation_input_tokens`),
/// so we return `input_tokens` verbatim.
pub fn uncached_input(input_tokens: u64, _cache_read: u64, _cache_write: u64) -> u64 {
    input_tokens
}

#[derive(Debug, Clone, PartialEq)]
enum BlockKind {
    Text,
    Thinking,
    ToolUse { id: String, name: String },
}

/// Streaming parser for the Anthropic SSE protocol.
#[derive(Debug, Default)]
pub struct AnthropicStreamParser {
    blocks: Vec<(usize, BlockKind)>,          // (event index, kind)
    tool_json: Vec<(String, String, String)>, // id, name, accumulated args
    /// Raw provider input_tokens (includes cache read + cache write).
    usage_input_raw: u64,
    usage_output: u64,
    usage_cache_read: u64,
    usage_cache_write: u64,
    usage_emitted: bool,
    stop_reason: Option<String>,
    saw_message_stop: bool,
    error: Option<String>,
}

impl AnthropicStreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    fn find_tool_mut(&mut self, id: &str) -> Option<&mut (String, String, String)> {
        self.tool_json.iter_mut().find(|(tid, _, _)| tid == id)
    }

    fn flush_tool_calls(&mut self, out: &mut Vec<StreamEvent>) {
        let pending: Vec<(String, String, String)> = std::mem::take(&mut self.tool_json);
        for (id, name, args) in pending {
            let parsed = parse_arguments(&args);
            out.push(StreamEvent::ToolCallEnd {
                id,
                name,
                arguments: parsed,
            });
        }
        self.blocks
            .retain(|(_, k)| !matches!(k, BlockKind::ToolUse { .. }));
    }

    fn emit_usage(&mut self, out: &mut Vec<StreamEvent>) {
        if self.usage_emitted {
            return;
        }
        self.usage_emitted = true;
        let input = uncached_input(
            self.usage_input_raw,
            self.usage_cache_read,
            self.usage_cache_write,
        );
        out.push(StreamEvent::Usage {
            input_tokens: input,
            output_tokens: self.usage_output,
            cache_read_tokens: self.usage_cache_read,
            cache_write_tokens: self.usage_cache_write,
        });
    }
}

fn parse_arguments(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    serde_json::from_str::<Value>(trimmed).unwrap_or_else(|_| json!({"_raw": trimmed}))
}

impl StreamParser for AnthropicStreamParser {
    fn parse(&mut self, event: &SseEvent) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        let Some(data) = event.json() else {
            return out;
        };
        let kind = data.get("type").and_then(|v| v.as_str()).unwrap_or("");
        // The `event:` header is advisory; some proxies only set `type` in the
        // payload. Prefer the payload, fall back to the header.
        let kind = if kind.is_empty() {
            event.event.as_str()
        } else {
            kind
        };

        match kind {
            "message_start" => {
                if let Some(msg) = data.get("message") {
                    if let Some(usage) = msg.get("usage") {
                        self.usage_input_raw = usage
                            .get("input_tokens")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        self.usage_output = usage
                            .get("output_tokens")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        self.usage_cache_read = usage
                            .get("cache_read_input_tokens")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        self.usage_cache_write = usage
                            .get("cache_creation_input_tokens")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                    }
                }
            }
            "content_block_start" => {
                let index = data.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                if let Some(block) = data.get("content_block") {
                    match block.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                        "text" => {
                            self.blocks.push((index, BlockKind::Text));
                            if let Some(text) = block.get("text").and_then(|v| v.as_str()) {
                                if !text.is_empty() {
                                    out.push(StreamEvent::TextDelta {
                                        delta: text.to_string(),
                                    });
                                }
                            }
                        }
                        "thinking" => {
                            self.blocks.push((index, BlockKind::Thinking));
                            if let Some(t) = block.get("thinking").and_then(|v| v.as_str()) {
                                if !t.is_empty() {
                                    out.push(StreamEvent::ThinkingDelta {
                                        delta: t.to_string(),
                                    });
                                }
                            }
                        }
                        "redacted_thinking" => {
                            self.blocks.push((index, BlockKind::Thinking));
                            out.push(StreamEvent::ThinkingDelta {
                                delta: "[Reasoning redacted]".to_string(),
                            });
                        }
                        "tool_use" => {
                            let id = block
                                .get("id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let name = block
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            self.blocks.push((
                                index,
                                BlockKind::ToolUse {
                                    id: id.clone(),
                                    name: name.clone(),
                                },
                            ));
                            self.tool_json
                                .push((id.clone(), name.clone(), String::new()));
                            out.push(StreamEvent::ToolCallStart {
                                id,
                                name: name.clone(),
                            });
                        }
                        _ => {}
                    }
                }
            }
            "content_block_delta" => {
                let index = data.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                if let Some(delta) = data.get("delta") {
                    let dtype = delta.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    match dtype {
                        "text_delta" => {
                            if let Some(text) = delta.get("text").and_then(|v| v.as_str()) {
                                if !text.is_empty() {
                                    out.push(StreamEvent::TextDelta {
                                        delta: text.to_string(),
                                    });
                                }
                            }
                        }
                        "thinking_delta" => {
                            if let Some(t) = delta.get("thinking").and_then(|v| v.as_str()) {
                                if !t.is_empty() {
                                    out.push(StreamEvent::ThinkingDelta {
                                        delta: t.to_string(),
                                    });
                                }
                            }
                        }
                        "signature_delta" => {
                            // Signatures are opaque; they belong on the
                            // thinking block when replayed. The core stream
                            // has no signature event, so keep the payload in
                            // the trailing `Done` stop_reason? No: it is
                            // surfaced through the block index, which the
                            // provider accumulates in `collect_stream` via the
                            // `Thinking` block. Nothing to emit here.
                        }
                        "input_json_delta" => {
                            let partial = delta
                                .get("partial_json")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let block = self.blocks.iter().find(|(i, _)| *i == index);
                            if let Some((_, BlockKind::ToolUse { id, .. })) = block {
                                let id = id.clone();
                                if let Some(tool) = self.find_tool_mut(&id) {
                                    tool.2.push_str(partial);
                                }
                                if !partial.is_empty() {
                                    out.push(StreamEvent::ToolCallDelta {
                                        id,
                                        delta: partial.to_string(),
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_stop" => {
                let index = data.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let block = self.blocks.iter().find(|(i, _)| *i == index).cloned();
                if let Some((_, BlockKind::ToolUse { id, .. })) = block {
                    let entry = self
                        .tool_json
                        .iter()
                        .find(|(tid, _, _)| *tid == id)
                        .cloned();
                    if let Some((id, name, args)) = entry {
                        self.tool_json.retain(|(tid, _, _)| *tid != id);
                        self.blocks.retain(|(i, _)| *i != index);
                        out.push(StreamEvent::ToolCallEnd {
                            id,
                            name,
                            arguments: parse_arguments(&args),
                        });
                    }
                }
            }
            "message_delta" => {
                if let Some(delta) = data.get("delta") {
                    if let Some(reason) = delta.get("stop_reason").and_then(|v| v.as_str()) {
                        self.stop_reason = Some(map_stop_reason(reason));
                    }
                }
                if let Some(usage) = data.get("usage") {
                    if let Some(v) = usage.get("output_tokens").and_then(|v| v.as_u64()) {
                        self.usage_output = v;
                    }
                    if let Some(v) = usage.get("input_tokens").and_then(|v| v.as_u64()) {
                        self.usage_input_raw = v;
                    }
                    if let Some(v) = usage
                        .get("cache_read_input_tokens")
                        .and_then(|v| v.as_u64())
                    {
                        self.usage_cache_read = v;
                    }
                    if let Some(v) = usage
                        .get("cache_creation_input_tokens")
                        .and_then(|v| v.as_u64())
                    {
                        self.usage_cache_write = v;
                    }
                }
            }
            "message_stop" => {
                self.saw_message_stop = true;
                self.emit_usage(&mut out);
            }
            "ping" => {}
            "error" => {
                let message = data
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown anthropic stream error")
                    .to_string();
                self.error = Some(message);
            }
            _ => {}
        }
        out
    }

    fn finish(&mut self) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        // Any tool call whose block never closed still gets finalized.
        self.flush_tool_calls(&mut out);
        if let Some(message) = self.error.take() {
            out.push(StreamEvent::Error {
                message,
                retryable: false,
            });
            return out;
        }
        if let Some(reason) = self.stop_reason.clone() {
            out.push(StreamEvent::Done {
                stop_reason: reason,
            });
        } else if self.saw_message_stop {
            out.push(StreamEvent::Done {
                stop_reason: "stop".to_string(),
            });
        } else {
            out.push(StreamEvent::Error {
                message: "anthropic stream ended without a stop reason".to_string(),
                retryable: true,
            });
        }
        out
    }
}

/// Convenience: create a parser for a stream.
pub fn parser() -> AnthropicStreamParser {
    AnthropicStreamParser::new()
}

/// Summarize a message for logging without leaking content.
pub fn message_count(req: &CompletionRequest) -> usize {
    req.messages.len()
}

/// Tool result text helper shared with the other protocols.
pub fn tool_result_text(msg: &Message) -> String {
    let mut out = String::new();
    for block in &msg.content {
        if let ContentBlock::ToolResult { content, .. } = block {
            out.push_str(content);
        }
    }
    if out.is_empty() {
        joined_text(msg)
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::decode_sse;
    use porcupine_core::{Model, ProviderId, ToolDefinition, ToolRisk, WireApi};

    fn model(overrides: Value) -> Model {
        let base = json!({
            "id": "claude-sonnet-4-5",
            "name": "Claude Sonnet 4.5",
            "provider": "anthropic",
            "api": "anthropic-messages",
            "baseUrl": "https://api.anthropic.com",
            "reasoning": true,
            "input": ["text", "image"],
            "cost": {"input": 3.0, "output": 15.0, "cacheRead": 0.3, "cacheWrite": 3.75},
            "contextWindow": 200000,
            "maxTokens": 64000
        });
        let mut merged = base;
        for (k, v) in overrides.as_object().unwrap() {
            merged[k] = v.clone();
        }
        serde_json::from_value(merged).unwrap()
    }

    fn request(model: Model) -> CompletionRequest {
        CompletionRequest {
            model,
            system: Some("You are Porcupine.".to_string()),
            messages: vec![Message::user("hello")],
            tools: vec![ToolDefinition {
                name: "read".into(),
                description: "Read a file".into(),
                parameters: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
                risk: ToolRisk::ReadOnly,
                category: "filesystem".into(),
            }],
            max_tokens: Some(4096),
            temperature: None,
            thinking_level: ThinkingLevel::Off,
            session_id: None,
            cache_breakpoints: true,
        }
    }

    #[test]
    fn body_has_cache_control_on_last_system_block() {
        let body = build_body(&request(model(json!({}))));
        let system = body["system"].as_array().unwrap();
        assert_eq!(system.len(), 1);
        assert_eq!(system[0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(body["model"], "claude-sonnet-4-5");
        assert_eq!(body["max_tokens"], 4096);
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(
            body["messages"][0]["content"],
            json!([{"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}}])
        );
    }

    #[test]
    fn body_cache_breakpoint_disabled() {
        let mut req = request(model(json!({})));
        req.cache_breakpoints = false;
        let body = build_body(&req);
        assert!(body["system"][0].get("cache_control").is_none());
        assert!(body["messages"][0]["content"]
            .get("cache_control")
            .is_none());
    }

    #[test]
    fn body_tools_use_input_schema() {
        let body = build_body(&request(model(json!({}))));
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "read");
        assert_eq!(tools[0]["input_schema"]["type"], "object");
        assert_eq!(tools[0]["input_schema"]["required"], json!(["path"]));
        assert!(tools[0].get("input_schema").is_some());
    }

    #[test]
    fn body_strict_tools_when_supported() {
        let body = build_body(&request(model(
            json!({"compat": {"supportsStrictTools": true}}),
        )));
        assert_eq!(body["tools"][0]["strict"], true);
        assert_eq!(
            body["tools"][0]["input_schema"]["additionalProperties"],
            false
        );
    }

    #[test]
    fn body_thinking_enabled_for_non_adaptive_model() {
        let mut req = request(model(json!({})));
        req.thinking_level = ThinkingLevel::High;
        let body = build_body(&req);
        let thinking = &body["thinking"];
        assert_eq!(thinking["type"], "enabled");
        let budget = thinking["budget_tokens"].as_u64().unwrap();
        assert!(budget >= MIN_THINKING_BUDGET);
        assert!(
            (budget as i64) < body["max_tokens"].as_i64().unwrap(),
            "budget must be < max_tokens"
        );
        // Temperature is dropped when thinking is enabled.
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn body_temperature_kept_without_thinking() {
        let mut req = request(model(json!({})));
        req.temperature = Some(0.2);
        let body = build_body(&req);
        assert_eq!(body["temperature"], 0.2);
        assert_eq!(body["thinking"]["type"], "disabled");
    }

    #[test]
    fn body_adaptive_thinking_uses_effort() {
        let mut req = request(model(json!({
            "compat": {"forceAdaptiveThinking": true},
            "thinkingLevelMap": {"off": null, "xhigh": "xhigh", "max": "max"}
        })));
        req.thinking_level = ThinkingLevel::XHigh;
        let body = build_body(&req);
        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
        assert_eq!(body["output_config"]["effort"], "xhigh");
    }

    #[test]
    fn body_adaptive_thinking_off_null_omits_field() {
        let mut req = request(model(json!({
            "compat": {"forceAdaptiveThinking": true},
            "thinkingLevelMap": {"off": null}
        })));
        req.thinking_level = ThinkingLevel::Off;
        let body = build_body(&req);
        assert!(body.get("thinking").is_none(), "{}", body);
    }

    #[test]
    fn body_adaptive_thinking_accepts_snake_case_flag_and_forces_over_budget() {
        // snake_case spelling of the compat flag.
        let mut req = request(model(json!({
            "compat": {"force_adaptive_thinking": true}
        })));
        req.thinking_level = ThinkingLevel::High;
        let body = build_body(&req);
        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
        assert_eq!(body["output_config"]["effort"], "high");
        // No budget_tokens on an adaptive request.
        assert!(body["thinking"].get("budget_tokens").is_none());

        // Without the flag the same model gets a budget instead.
        let mut plain = request(model(json!({})));
        plain.thinking_level = ThinkingLevel::High;
        let body = build_body(&plain);
        assert_eq!(body["thinking"]["type"], "enabled");
        assert!(body["thinking"]["budget_tokens"].as_u64().is_some());
    }

    #[test]
    fn body_non_reasoning_model_never_gets_thinking() {
        let mut req = request(model(json!({"reasoning": false})));
        req.thinking_level = ThinkingLevel::High;
        let body = build_body(&req);
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn thinking_budget_is_clamped_below_max_tokens() {
        let budget = thinking_budget(ThinkingLevel::Max, 8192);
        assert!(budget < 8192);
        assert_eq!(budget, 8192 - ANSWER_RESERVE);
        // Never below the minimum.
        let budget = thinking_budget(ThinkingLevel::Minimal, 65536);
        assert_eq!(budget, MIN_THINKING_BUDGET);
    }

    #[test]
    fn body_messages_convert_tool_calls_and_results() {
        let mut req = request(model(json!({})));
        req.messages = vec![
            Message::user("read the file"),
            Message::assistant(vec![
                ContentBlock::Thinking {
                    thinking: "let me look".into(),
                    signature: Some("sig-abc".into()),
                    redacted: None,
                },
                ContentBlock::text("reading"),
                ContentBlock::tool_call("toolu_1", "read", json!({"path": "a.txt"})),
            ]),
            Message::new(
                Role::Tool,
                vec![ContentBlock::tool_result(
                    "toolu_1",
                    Some("read".into()),
                    "hi",
                    false,
                )],
            ),
        ];
        let body = build_body(&req);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        // assistant turn includes thinking with signature + tool_use
        let assistant = &messages[1];
        assert_eq!(assistant["role"], "assistant");
        let blocks = assistant["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["signature"], "sig-abc");
        assert_eq!(blocks[1], json!({"type": "text", "text": "reading"}));
        assert_eq!(blocks[2]["type"], "tool_use");
        assert_eq!(blocks[2]["input"]["path"], "a.txt");
        // tool result becomes a user turn with tool_result block
        let tool = &messages[2];
        assert_eq!(tool["role"], "user");
        assert_eq!(tool["content"][0]["type"], "tool_result");
        assert_eq!(tool["content"][0]["tool_use_id"], "toolu_1");
        assert_eq!(tool["content"][0]["content"], "hi");
        assert_eq!(tool["content"][0]["is_error"], false);
    }

    #[test]
    fn body_user_images_become_image_blocks() {
        let mut req = request(model(json!({})));
        req.messages = vec![Message::new(
            Role::User,
            vec![
                ContentBlock::text("what is this?"),
                ContentBlock::image("image/png", "iVBORw0KGgo="),
            ],
        )];
        let body = build_body(&req);
        let content = &body["messages"][0]["content"];
        assert!(content.is_array());
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
        assert_eq!(content[1]["source"]["data"], "iVBORw0KGgo=");
    }

    #[test]
    fn body_thinking_without_signature_becomes_text() {
        let mut req = request(model(json!({})));
        req.messages = vec![Message::assistant(vec![
            ContentBlock::thinking("plain thought"),
            ContentBlock::text("answer"),
        ])];
        let body = build_body(&req);
        let blocks = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks[0], json!({"type": "text", "text": "plain thought"}));
    }

    #[test]
    fn body_redacted_thinking_replays_opaque_data() {
        let mut req = request(model(json!({})));
        req.messages = vec![Message::assistant(vec![ContentBlock::Thinking {
            thinking: String::new(),
            signature: Some("opaque-blob".into()),
            redacted: Some(true),
        }])];
        let body = build_body(&req);
        assert_eq!(
            body["messages"][0]["content"][0]["type"],
            "redacted_thinking"
        );
        assert_eq!(body["messages"][0]["content"][0]["data"], "opaque-blob");
    }

    #[test]
    fn body_consecutive_tool_results_merge_into_one_user_turn() {
        let mut req = request(model(json!({})));
        req.messages = vec![
            Message::assistant(vec![
                ContentBlock::tool_call("t1", "read", json!({})),
                ContentBlock::tool_call("t2", "read", json!({})),
            ]),
            Message::new(
                Role::Tool,
                vec![ContentBlock::tool_result("t1", None, "a", false)],
            ),
            Message::new(
                Role::Tool,
                vec![ContentBlock::tool_result("t2", None, "b", false)],
            ),
        ];
        let body = build_body(&req);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        let tool_turn = &messages[1];
        assert_eq!(tool_turn["role"], "user");
        assert_eq!(tool_turn["content"].as_array().unwrap().len(), 2);
    }

    fn parse_all(sse: &str) -> Vec<StreamEvent> {
        let mut parser = AnthropicStreamParser::new();
        let mut events = Vec::new();
        for ev in decode_sse(sse) {
            events.extend(parser.parse(&ev));
        }
        events.extend(parser.finish());
        events
    }

    const GOLDEN_TEXT_STREAM: &str = "\
event: message_start
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_01\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":2095,\"output_tokens\":1,\"cache_read_input_tokens\":1500,\"cache_creation_input_tokens\":95}}}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Let me \"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"check the file.\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"EqQBCgIYAhIM\"}}

event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":0}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Sure, \"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"reading it.\"}}

event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":1}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":42}}

event: message_stop
data: {\"type\":\"message_stop\"}

";

    #[test]
    fn golden_text_and_thinking_stream() {
        let events = parse_all(GOLDEN_TEXT_STREAM);
        let text: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::TextDelta { delta } => Some(delta.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Sure, reading it.");
        let thinking: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ThinkingDelta { delta } => Some(delta.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(thinking, "Let me check the file.");

        let usage = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Usage {
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                } => Some((
                    *input_tokens,
                    *output_tokens,
                    *cache_read_tokens,
                    *cache_write_tokens,
                )),
                _ => None,
            })
            .expect("usage event");
        // Anthropic's usage.input_tokens is already strictly the uncached input bucket.
        assert_eq!(usage, (2095, 42, 1500, 95));

        let done = events.iter().find_map(|e| match e {
            StreamEvent::Done { stop_reason } => Some(stop_reason.clone()),
            _ => None,
        });
        assert_eq!(done.as_deref(), Some("stop"));
    }

    #[test]
    fn golden_stream_is_chunk_boundary_agnostic() {
        use crate::sse::SseDecoder;
        let whole = parse_all(GOLDEN_TEXT_STREAM);

        // Feed the same body through a persistent decoder in chunks split at
        // every possible char boundary; the event sequence must be identical.
        let boundaries: Vec<usize> = GOLDEN_TEXT_STREAM
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(GOLDEN_TEXT_STREAM.len()))
            .collect();
        for &cut in boundaries.iter().skip(1) {
            let mut decoder = SseDecoder::new();
            let mut parser = AnthropicStreamParser::new();
            let mut events = Vec::new();
            for part in [&GOLDEN_TEXT_STREAM[..cut], &GOLDEN_TEXT_STREAM[cut..]] {
                for ev in decoder.push(part) {
                    events.extend(parser.parse(&ev));
                }
            }
            for ev in decoder.finish() {
                events.extend(parser.parse(&ev));
            }
            events.extend(parser.finish());
            assert_eq!(
                serde_json::to_string(&events).unwrap(),
                serde_json::to_string(&whole).unwrap(),
                "chunk cut at {cut}"
            );
        }
    }

    #[test]
    fn golden_tool_use_stream() {
        let sse = "\
event: message_start
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_02\",\"usage\":{\"input_tokens\":1000,\"output_tokens\":0}}}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"I'll read that.\"}}

event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":0}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01\",\"name\":\"read\",\"input\":{}}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"pa\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"th\\\":\\\"notes.txt\\\"}\"}}

event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":1}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":30}}

event: message_stop
data: {\"type\":\"message_stop\"}

";
        let events = parse_all(sse);
        assert!(events.iter().any(|e| matches!(e, StreamEvent::ToolCallStart { id, name } if id == "toolu_01" && name == "read")));
        let delta_count = events
            .iter()
            .filter(|e| matches!(e, StreamEvent::ToolCallDelta { id, .. } if id == "toolu_01"))
            .count();
        assert_eq!(delta_count, 2, "empty partial_json emits no delta");
        let end = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::ToolCallEnd {
                    id,
                    name,
                    arguments,
                } => Some((id.clone(), name.clone(), arguments.clone())),
                _ => None,
            })
            .expect("tool end");
        assert_eq!(end.0, "toolu_01");
        assert_eq!(end.1, "read");
        assert_eq!(end.2, json!({"path": "notes.txt"}));
        let done = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Done { stop_reason } => Some(stop_reason.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(done, "tool_use");
    }

    #[test]
    fn golden_tool_call_without_content_block_stop_is_flushed() {
        let sse = "\
event: message_start
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_02\",\"name\":\"grep\",\"input\":{}}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"pattern\\\":\\\"fn main\\\"}\"}}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":5}}

event: message_stop
data: {\"type\":\"message_stop\"}

";
        let events = parse_all(sse);
        let end = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::ToolCallEnd {
                    name, arguments, ..
                } => Some((name.clone(), arguments.clone())),
                _ => None,
            })
            .expect("flushed tool call");
        assert_eq!(end.0, "grep");
        assert_eq!(end.1, json!({"pattern": "fn main"}));
    }

    #[test]
    fn error_event_becomes_stream_error() {
        let sse = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        let events = parse_all(sse);
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::Error { message, .. } if message == "Overloaded")));
    }

    #[test]
    fn stream_without_stop_reason_is_an_error() {
        let sse = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n";
        let events = parse_all(sse);
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Error {
                retryable: true,
                ..
            }
        )));
    }

    #[test]
    fn ping_produces_no_deltas() {
        let sse = "event: ping\ndata: {\"type\":\"ping\"}\n\n                   event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n                   event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let events = parse_all(sse);
        assert!(events.iter().all(|e| !matches!(
            e,
            StreamEvent::TextDelta { .. } | StreamEvent::ThinkingDelta { .. }
        )));
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::Done { stop_reason } if stop_reason == "stop")));
    }

    #[test]
    fn uncached_input_accounting() {
        assert_eq!(uncached_input(2095, 1500, 95), 2095);
        assert_eq!(uncached_input(10, 50, 50), 10);
    }

    #[test]
    fn message_body_does_not_include_empty_system() {
        let mut req = request(model(json!({})));
        req.system = Some("   ".into());
        let body = build_body(&req);
        assert!(body.get("system").is_none());
    }

    #[test]
    fn wire_api_matches_model() {
        let m = model(json!({}));
        assert_eq!(m.api, WireApi::AnthropicMessages);
        let _: ProviderId = m.provider.clone();
    }
}
