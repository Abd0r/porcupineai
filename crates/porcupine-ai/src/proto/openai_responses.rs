//! OpenAI Responses API (`POST {base}/responses`).
//!
//! Converts the message list into Responses `input` items (`message`,
//! `reasoning`, `function_call`, `function_call_output`), sends
//! `reasoning: {effort, summary}` when thinking is enabled, and parses the
//! `response.*` SSE event family (including reasoning summary deltas and
//! streamed function-call arguments).

use crate::proto::{
    arguments_to_json, compat_bool, supports_developer_role, ReasoningHint, RoundF32, StreamParser,
};
use crate::sse::SseEvent;
use porcupine_core::{CompletionRequest, ContentBlock, Message, Role, StreamEvent};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// Minimum output-token budget accepted by the Responses API.
pub const MIN_OUTPUT_TOKENS: u64 = 16;

/// Build the request body.
pub fn build_body(req: &CompletionRequest) -> Value {
    let mut body = Map::new();
    body.insert("model".into(), Value::String(req.model.id.clone()));
    body.insert("stream".into(), json!(true));
    // The Responses API is stateless for us: `store: false` is the historical
    // default. A provider that rejects the field opts out with
    // `compat.supportsStore: false` (the key is also sent as `store: true` when
    // a catalog explicitly enables server-side storage).
    body.insert(
        "store".into(),
        json!(crate::proto::compat_bool(
            &req.model.compat,
            "supportsStore",
            false
        )),
    );
    let is_codex = req.model.provider.as_str() == "openai-codex";
    body.insert("input".into(), Value::Array(convert_input(req)));

    if is_codex {
        let instructions = req
            .system
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("You are a helpful assistant.");
        body.insert("instructions".into(), Value::String(instructions.to_string()));
        body.insert("text".into(), json!({"verbosity": "low"}));
        body.insert("include".into(), json!(["reasoning.encrypted_content"]));
        body.insert("tool_choice".into(), json!("auto"));
        body.insert("parallel_tool_calls".into(), json!(true));
    } else if let Some(max_tokens) = req.max_tokens.filter(|t| *t > 0) {
        body.insert(
            "max_output_tokens".into(),
            json!(max_tokens.max(MIN_OUTPUT_TOKENS)),
        );
    }
    if !is_codex {
        if let Some(temp) = req.temperature {
            body.insert("temperature".into(), json!(temp.round2()));
        }
    }
    if req.cache_breakpoints {
        if let Some(session) = req
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body.insert(
                "prompt_cache_key".into(),
                Value::String(session.chars().take(64).collect()),
            );
            if compat_bool(&req.model.compat, "supportsLongCacheRetention", false) {
                body.insert("prompt_cache_retention".into(), Value::String("24h".into()));
            }
        }
    }

    if !req.tools.is_empty() {
        let supports_strict =
            !is_codex && compat_bool(&req.model.compat, "supportsStrictMode", true);
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                let params = if t.parameters.is_object() {
                    t.parameters.clone()
                } else {
                    json!({"type": "object", "properties": {}})
                };
                let mut tool = json!({
                    "type": "function",
                    "name": t.name,
                    "description": t.description,
                    "parameters": params,
                });
                if supports_strict {
                    tool["strict"] = json!(true);
                }
                tool
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }

    if req.model.reasoning {
        let hint = ReasoningHint::from_request(req);
        if let Some(effort) = hint.effort() {
            body.insert(
                "reasoning".into(),
                json!({"effort": effort, "summary": "auto"}),
            );
            body.insert("include".into(), json!(["reasoning.encrypted_content"]));
        } else if !hint.off_disabled && !is_codex {
            body.insert("reasoning".into(), json!({"effort": "none"}));
        }
    }

    Value::Object(body)
}

fn convert_input(req: &CompletionRequest) -> Vec<Value> {
    let mut items: Vec<Value> = Vec::new();
    // `supportsDeveloperRole` defaults to `true` for the Responses API
    // (`OpenAIResponsesCompat` in `packages/ai/src/types.ts`).
    let is_codex = req.model.provider.as_str() == "openai-codex";
    let developer_role = supports_developer_role(&req.model.compat, true);

    if !is_codex {
        if let Some(system) = req.system.as_ref().filter(|s| !s.trim().is_empty()) {
            let role = if req.model.reasoning && developer_role {
                "developer"
            } else {
                "system"
            };
            items.push(json!({"role": role, "content": system}));
        }
    }

    for msg in &req.messages {
        match msg.role {
            Role::System => {
                let text = msg.text();
                if !text.trim().is_empty() {
                    if is_codex {
                        items.push(json!({
                            "role": "user",
                            "content": [{"type": "input_text", "text": text}],
                        }));
                    } else {
                        items.push(json!({"role": "system", "content": text}));
                    }
                }
            }
            Role::User => {
                if let Some(content) = user_content(msg) {
                    items.push(json!({"role": "user", "content": content}));
                }
            }
            Role::Assistant => {
                for block in &msg.content {
                    match block {
                        ContentBlock::Thinking {
                            thinking,
                            signature,
                            redacted,
                        } => {
                            // A JSON signature is a verbatim reasoning item from
                            // a previous response; replay it as-is so encrypted
                            // content stays paired. Plain-string signatures are
                            // not replayable.
                            if redacted == &Some(true) {
                                continue;
                            }
                            if let Some(sig) = signature {
                                if let Ok(item) = serde_json::from_str::<Value>(sig) {
                                    if item.is_object()
                                        && item.get("type").and_then(|v| v.as_str())
                                            == Some("reasoning")
                                    {
                                        items.push(item);
                                        continue;
                                    }
                                }
                            }
                            let _ = thinking;
                        }
                        ContentBlock::Text { text } => {
                            if text.trim().is_empty() {
                                continue;
                            }
                            items.push(json!({
                                "type": "message",
                                "role": "assistant",
                                "content": [{"type": "output_text", "text": text}],
                            }));
                        }
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            // Responses uses `call_id` for pairing; `id` is the
                            // optional item id. We generate synthetic ids that
                            // are valid `fc_` item ids.
                            let (call_id, item_id) = split_tool_call_id(id);
                            let mut item = json!({
                                "type": "function_call",
                                "call_id": call_id,
                                "name": name,
                                "arguments": serde_json::to_string(&arguments_to_json(arguments))
                                    .unwrap_or_else(|_| "{}".into()),
                            });
                            if let Some(item_id) = item_id {
                                item["id"] = json!(item_id);
                            }
                            items.push(item);
                        }
                        _ => {}
                    }
                }
            }
            Role::Tool => {
                for block in &msg.content {
                    if let ContentBlock::ToolResult {
                        tool_call_id,
                        content,
                        ..
                    } = block
                    {
                        let (call_id, _) = split_tool_call_id(tool_call_id);
                        items.push(json!({
                            "type": "function_call_output",
                            "call_id": call_id,
                            "output": content,
                        }));
                    }
                }
            }
        }
    }
    items
}

/// Split a `call_id|item_id` composite id (the convention used when we stitch
/// call ids back onto the item id) into `(call_id, Option<item_id>)`.
fn split_tool_call_id(id: &str) -> (String, Option<String>) {
    match id.split_once('|') {
        Some((call, item)) if !call.is_empty() => (
            call.to_string(),
            if item.starts_with("fc_") {
                Some(item.to_string())
            } else {
                None
            },
        ),
        _ => (id.to_string(), None),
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
        return Some(json!([{"type": "input_text", "text": text}]));
    }
    let parts: Vec<Value> = msg
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(json!({"type": "input_text", "text": text})),
            ContentBlock::Image { mime_type, data } => Some(json!({
                "type": "input_image",
                "detail": "auto",
                "image_url": format!("data:{mime_type};base64,{data}"),
            })),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(Value::Array(parts))
    }
}

/// Map a Responses status to a normalized stop reason.
pub fn map_status(status: &str) -> String {
    match status {
        "completed" => "stop",
        "incomplete" => "length",
        "failed" | "cancelled" => "error",
        "in_progress" | "queued" => "stop",
        other => other,
    }
    .to_string()
}

#[derive(Debug, Clone)]
struct PendingToolCall {
    id: String,
    name: String,
    args: String,
}

impl PendingToolCall {
    fn new(id: String, name: String) -> Self {
        Self {
            id,
            name,
            args: String::new(),
        }
    }
}

/// Streaming parser for the Responses SSE protocol.
#[derive(Debug, Default)]
pub struct ResponsesStreamParser {
    /// output_index -> pending function call
    calls: HashMap<u64, PendingToolCall>,
    /// output_index -> tool call already emitted `ToolCallEnd`
    finished: HashMap<u64, (String, String)>,
    usage_emitted: bool,
    saw_terminal: bool,
    stop_reason: Option<String>,
    error: Option<(String, bool)>,
}

impl ResponsesStreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    fn call_for(&mut self, output_index: u64, item: Option<&Value>) -> &mut PendingToolCall {
        let id_from_item = item.and_then(|i| {
            i.get("call_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
        let name_from_item = item.and_then(|i| {
            i.get("name")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
        let id = id_from_item.unwrap_or_else(|| format!("call_{output_index}"));
        let name = name_from_item.unwrap_or_default();
        self.calls
            .entry(output_index)
            .or_insert_with(|| PendingToolCall::new(id, name))
    }

    fn emit_usage(&mut self, out: &mut Vec<StreamEvent>, usage: &Value) {
        if self.usage_emitted || !usage.is_object() {
            return;
        }
        self.usage_emitted = true;
        let input_total = usage
            .get("input_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let output = usage
            .get("output_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let cached = usage
            .get("input_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let cache_write = usage
            .get("input_tokens_details")
            .and_then(|d| d.get("cache_write_tokens"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        out.push(StreamEvent::Usage {
            input_tokens: input_total.saturating_sub(cached.saturating_add(cache_write)),
            output_tokens: output,
            cache_read_tokens: cached,
            cache_write_tokens: cache_write,
        });
    }
}

impl StreamParser for ResponsesStreamParser {
    fn parse(&mut self, event: &SseEvent) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        if event.is_done_sentinel() {
            return out;
        }
        let Some(data) = event.json() else {
            return out;
        };
        let kind = data
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or(event.event.as_str());

        match kind {
            "response.created" => {}
            "response.output_item.added" => {
                let output_index = data
                    .get("output_index")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if let Some(item) = data.get("item") {
                    if item.get("type").and_then(|v| v.as_str()) == Some("function_call") {
                        let id = item
                            .get("call_id")
                            .and_then(|v| v.as_str())
                            .or_else(|| item.get("id").and_then(|v| v.as_str()))
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| format!("call_{output_index}"));
                        let name = item
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        self.calls
                            .insert(output_index, PendingToolCall::new(id.clone(), name.clone()));
                        out.push(StreamEvent::ToolCallStart { id, name });
                    }
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = data.get("delta").and_then(|v| v.as_str()) {
                    if !delta.is_empty() {
                        out.push(StreamEvent::ThinkingDelta {
                            delta: delta.to_string(),
                        });
                    }
                }
            }
            "response.reasoning_summary_part.done" => {
                out.push(StreamEvent::ThinkingDelta {
                    delta: "\n\n".to_string(),
                });
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                if let Some(delta) = data.get("delta").and_then(|v| v.as_str()) {
                    if !delta.is_empty() {
                        out.push(StreamEvent::TextDelta {
                            delta: delta.to_string(),
                        });
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let output_index = data
                    .get("output_index")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if let Some(delta) = data.get("delta").and_then(|v| v.as_str()) {
                    let call = self.call_for(output_index, None);
                    let id = call.id.clone();
                    call.args.push_str(delta);
                    if !delta.is_empty() {
                        out.push(StreamEvent::ToolCallDelta {
                            id,
                            delta: delta.to_string(),
                        });
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let output_index = data
                    .get("output_index")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if let Some(args) = data.get("arguments").and_then(|v| v.as_str()) {
                    let call = self.call_for(output_index, None);
                    call.args = args.to_string();
                }
            }
            "response.output_item.done" => {
                let output_index = data
                    .get("output_index")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if let Some(item) = data.get("item") {
                    if item.get("type").and_then(|v| v.as_str()) == Some("function_call") {
                        let call = self.call_for(output_index, Some(item));
                        if let Some(args) = item.get("arguments").and_then(|v| v.as_str()) {
                            if !args.trim().is_empty() {
                                call.args = args.to_string();
                            }
                        }
                        let id = call.id.clone();
                        let name = call.name.clone();
                        let raw = std::mem::take(&mut call.args);
                        let args_text = if raw.trim().is_empty() {
                            "{}".to_string()
                        } else {
                            raw
                        };
                        let arguments = serde_json::from_str(&args_text)
                            .unwrap_or_else(|_| json!({"_raw": args_text}));
                        self.finished
                            .insert(output_index, (id.clone(), name.clone()));
                        self.calls.remove(&output_index);
                        out.push(StreamEvent::ToolCallEnd {
                            id,
                            name,
                            arguments,
                        });
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                self.saw_terminal = true;
                if let Some(resp) = data.get("response") {
                    if let Some(usage) = resp.get("usage") {
                        self.emit_usage(&mut out, usage);
                    }
                    if let Some(status) = resp.get("status").and_then(|v| v.as_str()) {
                        self.stop_reason = Some(map_status(status));
                    } else {
                        self.stop_reason = Some("stop".to_string());
                    }
                } else {
                    self.stop_reason = Some("stop".to_string());
                }
            }
            "response.failed" => {
                self.saw_terminal = true;
                let detail = data.get("response").and_then(|r| r.get("error"));
                let msg = detail
                    .and_then(|e| e.get("message"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "response failed".to_string());
                let code = detail
                    .and_then(|e| e.get("code"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let message = if code.is_empty() {
                    msg
                } else {
                    format!("{code}: {msg}")
                };
                self.error = Some((message, false));
            }
            "error" => {
                let msg = data
                    .get("message")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| {
                        data.get("error")
                            .and_then(|e| e.get("message"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                    })
                    .unwrap_or_else(|| "responses stream error".to_string());
                let code = data.get("code").and_then(|v| v.as_str()).unwrap_or("");
                let message = if code.is_empty() {
                    msg
                } else {
                    format!("{code}: {msg}")
                };
                self.error = Some((message, false));
            }
            _ => {}
        }
        out
    }

    fn finish(&mut self) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        // Any function call whose output_item.done never arrived is finalized
        // from what we buffered.
        let mut pending: Vec<(u64, PendingToolCall)> = self
            .calls
            .drain()
            .filter(|(idx, _)| !self.finished.contains_key(idx))
            .collect();
        pending.sort_by_key(|(i, _)| *i);
        for (idx, call) in pending {
            let args_text = if call.args.trim().is_empty() {
                "{}".to_string()
            } else {
                call.args
            };
            let arguments =
                serde_json::from_str(&args_text).unwrap_or_else(|_| json!({"_raw": args_text}));
            out.push(StreamEvent::ToolCallEnd {
                id: call.id,
                name: call.name,
                arguments,
            });
            self.finished.insert(idx, (String::new(), String::new()));
        }
        if let Some((message, retryable)) = self.error.take() {
            out.push(StreamEvent::Error { message, retryable });
            return out;
        }
        if let Some(reason) = self.stop_reason.take() {
            out.push(StreamEvent::Done {
                stop_reason: reason,
            });
        } else if self.saw_terminal {
            out.push(StreamEvent::Done {
                stop_reason: "stop".to_string(),
            });
        } else {
            out.push(StreamEvent::Error {
                message: "responses stream ended before a terminal event".to_string(),
                retryable: true,
            });
        }
        out
    }
}

/// Convenience constructor.
pub fn parser() -> ResponsesStreamParser {
    ResponsesStreamParser::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::decode_sse;
    use porcupine_core::{Model, ThinkingLevel, ToolDefinition, ToolRisk};

    fn model(overrides: Value) -> Model {
        let mut base = json!({
            "id": "gpt-5.2",
            "name": "GPT-5.2",
            "provider": "openai",
            "api": "openai-responses",
            "baseUrl": "https://api.openai.com/v1",
            "reasoning": true,
            "input": ["text", "image"],
            "cost": {"input": 1.25, "output": 10.0, "cacheRead": 0.125, "cacheWrite": 0},
            "contextWindow": 400000,
            "maxTokens": 128000
        });
        for (k, v) in overrides.as_object().unwrap() {
            base[k] = v.clone();
        }
        serde_json::from_value(base).unwrap()
    }

    fn request(model: Model) -> CompletionRequest {
        CompletionRequest {
            model,
            system: Some("You are Porcupine.".into()),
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
            thinking_level: ThinkingLevel::Medium,
            session_id: Some("sess-9".into()),
            cache_breakpoints: true,
        }
    }

    #[test]
    fn body_store_defaults_false_and_turns_true_when_compat_enables_it() {
        // Default (no compat entry): stateless, as before.
        let body = build_body(&request(model(json!({}))));
        assert_eq!(body["store"], false);

        let body = build_body(&request(model(json!({"compat": {"supportsStore": false}}))));
        assert_eq!(body["store"], false);

        // A catalog entry that explicitly enables the field flips it.
        let body = build_body(&request(model(json!({"compat": {"supportsStore": true}}))));
        assert_eq!(body["store"], true);
        // The snake_case spelling is accepted too.
        let body = build_body(&request(model(json!({"compat": {"supports_store": true}}))));
        assert_eq!(body["store"], true);
    }

    #[test]
    fn body_developer_role_defaults_true_and_can_be_disabled() {
        let body = build_body(&request(model(json!({}))));
        assert_eq!(body["input"][0]["role"], "developer");

        let body = build_body(&request(model(
            json!({"compat": {"supportsDeveloperRole": false}}),
        )));
        assert_eq!(body["input"][0]["role"], "system");

        // A non-reasoning model never uses the developer role.
        let body = build_body(&request(model(
            json!({"reasoning": false, "compat": {"supportsDeveloperRole": true}}),
        )));
        assert_eq!(body["input"][0]["role"], "system");
    }

    #[test]
    fn body_basics() {
        let body = build_body(&request(model(json!({}))));
        assert_eq!(body["model"], "gpt-5.2");
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["max_output_tokens"], 4096);
        assert_eq!(body["prompt_cache_key"], "sess-9");
        assert_eq!(
            body["input"][0],
            json!({"role": "developer", "content": "You are Porcupine."})
        );
        assert_eq!(
            body["input"][1],
            json!({"role": "user", "content": [{"type": "input_text", "text": "hello"}]})
        );
    }

    #[test]
    fn body_tools_are_flat_function_definitions() {
        let body = build_body(&request(model(json!({}))));
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["name"], "read");
        assert_eq!(tools[0]["parameters"]["type"], "object");
        assert_eq!(tools[0]["strict"], true);
    }

    #[test]
    fn body_reasoning_config_when_thinking_enabled() {
        let mut req = request(model(json!({})));
        req.thinking_level = ThinkingLevel::High;
        let body = build_body(&req);
        assert_eq!(
            body["reasoning"],
            json!({"effort": "high", "summary": "auto"})
        );
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    }

    #[test]
    fn body_reasoning_uses_catalog_map() {
        let mut req = request(model(json!({"thinkingLevelMap": {"minimal": "low"}})));
        req.thinking_level = ThinkingLevel::Minimal;
        let body = build_body(&req);
        assert_eq!(body["reasoning"]["effort"], "low");
    }

    #[test]
    fn body_reasoning_off() {
        let mut req = request(model(json!({})));
        req.thinking_level = ThinkingLevel::Off;
        let body = build_body(&req);
        assert_eq!(body["reasoning"], json!({"effort": "none"}));
        assert!(body.get("include").is_none());
    }

    #[test]
    fn body_reasoning_off_null_omits_config() {
        let mut req = request(model(json!({"thinkingLevelMap": {"off": null}})));
        req.thinking_level = ThinkingLevel::Off;
        let body = build_body(&req);
        assert!(body.get("reasoning").is_none());
    }

    #[test]
    fn body_tool_call_and_output_items() {
        let mut req = request(model(json!({})));
        req.messages = vec![
            Message::user("read a.txt"),
            Message::assistant(vec![ContentBlock::tool_call(
                "call_1",
                "read",
                json!({"path": "a.txt"}),
            )]),
            Message::new(
                Role::Tool,
                vec![ContentBlock::tool_result(
                    "call_1",
                    Some("read".into()),
                    "contents",
                    false,
                )],
            ),
        ];
        let body = build_body(&req);
        let input = body["input"].as_array().unwrap();
        let call = input.iter().find(|i| i["type"] == "function_call").unwrap();
        assert_eq!(call["call_id"], "call_1");
        assert_eq!(call["name"], "read");
        assert_eq!(call["arguments"], "{\"path\":\"a.txt\"}");
        let output = input
            .iter()
            .find(|i| i["type"] == "function_call_output")
            .unwrap();
        assert_eq!(output["call_id"], "call_1");
        assert_eq!(output["output"], "contents");
    }

    #[test]
    fn body_replays_reasoning_item_from_json_signature() {
        let mut req = request(model(json!({})));
        let reasoning_item =
            json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "abc", "summary": []});
        req.messages = vec![Message::assistant(vec![
            ContentBlock::Thinking {
                thinking: "hmm".into(),
                signature: Some(reasoning_item.to_string()),
                redacted: None,
            },
            ContentBlock::text("answer"),
        ])];
        let body = build_body(&req);
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[1]["type"], "reasoning");
        assert_eq!(input[1]["encrypted_content"], "abc");
        assert_eq!(input[2]["type"], "message");
        assert_eq!(input[2]["content"][0]["text"], "answer");
    }

    #[test]
    fn body_skips_plain_string_thinking_signature() {
        let mut req = request(model(json!({})));
        req.messages = vec![Message::assistant(vec![
            ContentBlock::Thinking {
                thinking: "hmm".into(),
                signature: Some("reasoning_content".into()),
                redacted: None,
            },
            ContentBlock::text("answer"),
        ])];
        let body = build_body(&req);
        let input = body["input"].as_array().unwrap();
        assert!(input.iter().all(|i| i["type"] != "reasoning"));
        assert!(input.iter().any(|i| i["type"] == "message"));
    }

    #[test]
    fn body_user_images_become_input_image() {
        let mut req = request(model(json!({})));
        req.messages = vec![Message::new(
            Role::User,
            vec![
                ContentBlock::text("what?"),
                ContentBlock::image("image/png", "AAAA"),
            ],
        )];
        let body = build_body(&req);
        let content = &body["input"][1]["content"];
        assert_eq!(content[0], json!({"type": "input_text", "text": "what?"}));
        assert_eq!(content[1]["type"], "input_image");
        assert_eq!(content[1]["image_url"], "data:image/png;base64,AAAA");
    }

    #[test]
    fn composite_call_ids_are_split() {
        let (call, item) = split_tool_call_id("call_1|fc_abc");
        assert_eq!(call, "call_1");
        assert_eq!(item.as_deref(), Some("fc_abc"));
        let (call, item) = split_tool_call_id("call_1");
        assert_eq!(call, "call_1");
        assert!(item.is_none());
    }

    fn parse_all(sse: &str) -> Vec<StreamEvent> {
        let mut parser = ResponsesStreamParser::new();
        let mut events = Vec::new();
        for ev in decode_sse(sse) {
            events.extend(parser.parse(&ev));
        }
        events.extend(parser.finish());
        events
    }

    const GOLDEN_STREAM: &str = "\
event: response.created
data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\"}}

event: response.output_item.added
data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[]}}

event: response.reasoning_summary_text.delta
data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"delta\":\"Checking the file\"}

event: response.reasoning_summary_part.done
data: {\"type\":\"response.reasoning_summary_part.done\",\"output_index\":0}

event: response.reasoning_summary_text.delta
data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"delta\":\"then answering.\"}

event: response.output_item.done
data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"encrypted_content\":\"enc123\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"Checking the file\"}]}}

event: response.output_item.added
data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}

event: response.output_text.delta
data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"delta\":\"I will read \"}

event: response.output_text.delta
data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"delta\":\"the file.\"}

event: response.output_item.done
data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"I will read the file.\"}]}}

event: response.output_item.added
data: {\"type\":\"response.output_item.added\",\"output_index\":2,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_abc\",\"name\":\"read\",\"arguments\":\"\"}}

event: response.function_call_arguments.delta
data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":2,\"delta\":\"{\\\"path\\\":\"}

event: response.function_call_arguments.delta
data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":2,\"delta\":\"\\\"notes.txt\\\"}\"}

event: response.output_item.done
data: {\"type\":\"response.output_item.done\",\"output_index\":2,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_abc\",\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"notes.txt\\\"}\",\"status\":\"completed\"}}

event: response.completed
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":500,\"output_tokens\":60,\"input_tokens_details\":{\"cached_tokens\":400}}}}

";
    #[test]
    fn golden_responses_stream() {
        let events = parse_all(GOLDEN_STREAM);

        let text: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::TextDelta { delta } => Some(delta.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "I will read the file.");

        let thinking: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ThinkingDelta { delta } => Some(delta.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(thinking, "Checking the file\n\nthen answering.");

        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::ToolCallStart { id, name } if id == "call_abc" && name == "read")));
        let deltas: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCallDelta { delta, .. } => Some(delta.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            deltas,
            vec!["{\"path\":".to_string(), "\"notes.txt\"}".to_string()]
        );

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
            .expect("tool call end");
        assert_eq!(end.0, "call_abc");
        assert_eq!(end.1, "read");
        assert_eq!(end.2, json!({"path": "notes.txt"}));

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
            .expect("usage");
        assert_eq!(usage, (100, 60, 400, 0));

        let done = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Done { stop_reason } => Some(stop_reason.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(done, "stop");
    }

    #[test]
    fn golden_stream_chunk_boundary_agnostic() {
        use crate::sse::SseDecoder;
        let whole = parse_all(GOLDEN_STREAM);
        let mut decoder = SseDecoder::new();
        let mut parser = ResponsesStreamParser::new();
        let mut events = Vec::new();
        let chars: Vec<char> = GOLDEN_STREAM.chars().collect();
        for slice in chars.chunks(11) {
            let s: String = slice.iter().collect();
            for ev in decoder.push(&s) {
                events.extend(parser.parse(&ev));
            }
        }
        for ev in decoder.finish() {
            events.extend(parser.parse(&ev));
        }
        events.extend(parser.finish());
        assert_eq!(
            serde_json::to_string(&events).unwrap(),
            serde_json::to_string(&whole).unwrap()
        );
    }

    #[test]
    fn incomplete_status_maps_to_length() {
        let sse = "event: response.completed\ndata: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"r\",\"status\":\"incomplete\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n";
        let events = parse_all(sse);
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::Done { stop_reason } if stop_reason == "length")));
    }

    #[test]
    fn response_failed_becomes_error() {
        let sse = "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"server_error\",\"message\":\"boom\"}}}\n\n";
        let events = parse_all(sse);
        assert!(events.iter().any(
            |e| matches!(e, StreamEvent::Error { message, .. } if message == "server_error: boom")
        ));
    }

    #[test]
    fn error_event_becomes_error() {
        let sse = "event: error\ndata: {\"type\":\"error\",\"code\":\"rate_limit_exceeded\",\"message\":\"slow down\"}\n\n";
        let events = parse_all(sse);
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::Error { message, .. } if message == "rate_limit_exceeded: slow down")));
    }

    #[test]
    fn stream_without_terminal_event_is_retryable_error() {
        let sse = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n";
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
    fn function_call_finalized_even_without_output_item_done() {
        let sse = "\
event: response.output_item.added
data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_x\",\"name\":\"grep\",\"arguments\":\"\"}}

event: response.function_call_arguments.delta
data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{\\\"pattern\\\":\\\"fn\\\"}\"}

event: response.completed
data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}

";
        let events = parse_all(sse);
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
            .unwrap();
        assert_eq!(end.0, "call_x");
        assert_eq!(end.1, "grep");
        assert_eq!(end.2, json!({"pattern": "fn"}));
    }

    #[test]
    fn output_item_done_arguments_take_precedence() {
        let sse = "\
event: response.output_item.added
data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_y\",\"name\":\"read\",\"arguments\":\"\"}}

event: response.function_call_arguments.delta
data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{\\\"path\\\":\\\"partial\"}

event: response.output_item.done
data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_y\",\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"full.txt\\\"}\"}}

event: response.completed
data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}

";
        let events = parse_all(sse);
        let end = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::ToolCallEnd { arguments, .. } => Some(arguments.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(end, json!({"path": "full.txt"}));
    }
}
