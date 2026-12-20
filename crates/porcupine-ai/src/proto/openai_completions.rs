//! OpenAI Chat Completions API (`POST {base}/chat/completions`).
//!
//! Covers OpenAI proper plus the many OpenAI-compatible gateways, including
//! DeepSeek/Qwen style reasoning (`delta.reasoning_content` / `delta.reasoning`)
//! and streamed tool calls with incremental `function.arguments`.

use crate::proto::{
    arguments_to_json, max_tokens_field, supports_developer_role, supports_store, thinking_format,
    ReasoningHint, RoundF32, StreamParser,
};
use crate::sse::SseEvent;
use porcupine_core::{CompletionRequest, ContentBlock, Message, Role, StreamEvent};
use serde_json::{json, Map, Value};

/// Build the request body.
pub fn build_body(req: &CompletionRequest) -> Value {
    let mut body = Map::new();
    body.insert("model".into(), Value::String(req.model.id.clone()));
    body.insert("stream".into(), json!(true));
    body.insert("stream_options".into(), json!({"include_usage": true}));

    let compat = &req.model.compat;
    // `supportsDeveloperRole` defaults to `false` for completions
    // (`OpenAICompletionsCompat`).
    let developer_role = supports_developer_role(compat, false);
    let max_tokens_field = max_tokens_field(compat).to_string();
    let requires_reasoning_content =
        crate::proto::compat_bool(compat, "requiresReasoningContentOnAssistantMessages", false);
    // `store: false` is only sent when the provider says it accepts the field
    // (`if (compat.supportsStore) params.store = false;`).
    if supports_store(compat) {
        body.insert("store".into(), json!(false));
    }

    let mut messages: Vec<Value> = Vec::new();
    if let Some(system) = req.system.as_ref().filter(|s| !s.trim().is_empty()) {
        let role = if req.model.reasoning && developer_role {
            "developer"
        } else {
            "system"
        };
        messages.push(json!({"role": role, "content": system}));
    }

    let last_user_idx = req.messages.iter().rposition(|m| m.role == Role::User);

    for (msg_idx, msg) in req.messages.iter().enumerate() {
        match msg.role {
            Role::System => {
                let text = msg.text();
                if !text.trim().is_empty() {
                    messages.push(json!({"role": "system", "content": text}));
                }
            }
            Role::User => {
                if let Some(content) = user_content(msg) {
                    messages.push(json!({"role": "user", "content": content}));
                }
            }
            Role::Assistant => {
                let mut assistant = Map::new();
                assistant.insert("role".into(), Value::String("assistant".into()));
                let text = msg.text();
                let thinking = msg.thinking();

                // Drop long prior-turn reasoning across turn boundaries so earlier
                // assistant turns stay compact while preserving short traces when required.
                let is_prior_turn = last_user_idx.is_some_and(|u| msg_idx < u);
                let skip_old_thinking = is_prior_turn && thinking.len() > 256;

                if !thinking.trim().is_empty() && !skip_old_thinking {
                    // Preserve the provider's reasoning field name when known
                    // (e.g. `reasoning_content` for DeepSeek/Qwen).
                    let mut field = reasoning_field_for(msg);
                    if req.model.provider.as_str() == "opencode-go" && field == "reasoning" {
                        field = "reasoning_content".to_string();
                    }
                    assistant.insert(field, Value::String(thinking));
                    if !text.trim().is_empty() {
                        assistant.insert("content".into(), Value::String(text));
                    } else {
                        assistant.insert("content".into(), Value::Null);
                    }
                } else {
                    assistant.insert(
                        "content".into(),
                        if text.trim().is_empty() {
                            Value::Null
                        } else {
                            Value::String(text)
                        },
                    );
                }

                let tool_calls: Vec<Value> = msg
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => Some(json!({
                            "id": id,
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": serde_json::to_string(&arguments_to_json(arguments))
                                    .unwrap_or_else(|_| "{}".into()),
                            }
                        })),
                        _ => None,
                    })
                    .collect();
                if !tool_calls.is_empty() {
                    assistant.insert("tool_calls".into(), Value::Array(tool_calls));
                }
                if requires_reasoning_content
                    && req.model.reasoning
                    && !assistant.contains_key("reasoning_content")
                {
                    assistant.insert("reasoning_content".into(), Value::String(String::new()));
                }
                // An assistant message with neither content nor tool calls is
                // rejected by some providers; skip it.
                let has_content = assistant
                    .get("content")
                    .map(|c| !c.is_null())
                    .unwrap_or(false);
                let has_tools = assistant.contains_key("tool_calls");
                if has_content || has_tools {
                    messages.push(Value::Object(assistant));
                }
            }
            Role::Tool => {
                for block in &msg.content {
                    if let ContentBlock::ToolResult {
                        tool_call_id,
                        content,
                        tool_name,
                        ..
                    } = block
                    {
                        let mut tool_msg = Map::new();
                        tool_msg.insert("role".into(), Value::String("tool".into()));
                        tool_msg.insert("tool_call_id".into(), Value::String(tool_call_id.clone()));
                        tool_msg.insert("content".into(), Value::String(content.clone()));
                        if let Some(name) = tool_name {
                            tool_msg.insert("name".into(), Value::String(name.clone()));
                        }
                        messages.push(Value::Object(tool_msg));
                    }
                }
            }
        }
    }
    let mut tools: Option<Vec<Value>> = if !req.tools.is_empty() {
        Some(
            req.tools
                .iter()
                .map(|t| {
                    let params = if t.parameters.is_object() {
                        t.parameters.clone()
                    } else {
                        json!({"type": "object", "properties": {}})
                    };
                    json!({
                        "type": "function",
                        "function": {"name": t.name, "description": t.description, "parameters": params}
                    })
                })
                .collect(),
        )
    } else {
        None
    };

    // Match TS `openai-completions.ts`: apply Anthropic-style ephemeral cache
    // breakpoints (system, last tool, last conversation message) when configured
    // via `compat.cacheControlFormat == "anthropic"` or OpenRouter Anthropic models.
    if req.cache_breakpoints && uses_anthropic_cache_control(req) {
        apply_anthropic_cache_control(&mut messages, tools.as_deref_mut());
    }

    body.insert("messages".into(), Value::Array(messages));
    if let Some(tools_arr) = tools {
        body.insert("tools".into(), Value::Array(tools_arr));
    }

    // Match TS `openai-completions.ts`: send session-scoped `prompt_cache_key`
    // for OpenAI endpoints (or compat-declared long cache retention) for replica affinity.
    if req.cache_breakpoints {
        if let Some(key) = prompt_cache_key(req) {
            body.insert("prompt_cache_key".into(), Value::String(key));
            if crate::proto::compat_bool(&req.model.compat, "supportsLongCacheRetention", false) {
                body.insert("prompt_cache_retention".into(), Value::String("24h".into()));
            }
        }
    }

    if let Some(max_tokens) = req.max_tokens {
        if max_tokens > 0 {
            body.insert(max_tokens_field, json!(max_tokens));
        }
    }
    if let Some(temp) = req.temperature {
        body.insert("temperature".into(), json!(temp.round2()));
    }

    apply_thinking(&mut body, req);

    Value::Object(body)
}

/// Emit the provider-specific thinking knobs.
fn apply_thinking(body: &mut Map<String, Value>, req: &CompletionRequest) {
    if !req.model.reasoning {
        return;
    }
    let hint = ReasoningHint::from_request(req);
    let format = thinking_format(&req.model.compat);
    let supports_effort =
        crate::proto::compat_bool(&req.model.compat, "supportsReasoningEffort", true);
    let effort = hint.effort();
    let enabled = hint.enabled();

    match format {
        "deepseek" => {
            if enabled {
                body.insert("thinking".into(), json!({"type": "enabled"}));
            } else if !hint.off_disabled {
                body.insert("thinking".into(), json!({"type": "disabled"}));
            }
            if let Some(effort) = effort.as_deref() {
                if supports_effort {
                    body.insert("reasoning_effort".into(), json!(effort));
                }
            }
        }
        "qwen" => {
            body.insert("enable_thinking".into(), json!(enabled));
            if let Some(effort) = effort.as_deref() {
                if supports_effort {
                    body.insert("reasoning_effort".into(), json!(effort));
                }
            }
        }
        "qwen-chat-template" => {
            body.insert(
                "chat_template_kwargs".into(),
                json!({"enable_thinking": enabled, "preserve_thinking": true}),
            );
        }
        "zai" => {
            if enabled {
                body.insert(
                    "thinking".into(),
                    json!({"type": "enabled", "clear_thinking": false}),
                );
            } else {
                body.insert("thinking".into(), json!({"type": "disabled"}));
            }
            if let Some(effort) = effort.as_deref() {
                if supports_effort {
                    body.insert("reasoning_effort".into(), json!(effort));
                }
            }
        }
        "openrouter" => {
            if let Some(effort) = effort.as_deref() {
                body.insert("reasoning".into(), json!({"effort": effort}));
            } else if !hint.off_disabled {
                body.insert("reasoning".into(), json!({"effort": "none"}));
            }
        }
        "together" => {
            body.insert("reasoning".into(), json!({"enabled": enabled}));
            if let Some(effort) = effort.as_deref() {
                if supports_effort {
                    body.insert("reasoning_effort".into(), json!(effort));
                }
            }
        }
        "string-thinking" => {
            if let Some(effort) = effort.as_deref() {
                body.insert("thinking".into(), json!(effort));
            } else if !hint.off_disabled {
                body.insert("thinking".into(), json!("none"));
            }
        }
        "ant-ling" => {
            if let Some(effort) = effort.as_deref() {
                body.insert("reasoning".into(), json!({"effort": effort}));
            }
        }
        // "" (unset) or "chat-template": OpenAI-style reasoning_effort.
        _ => {
            if let Some(effort) = effort.as_deref() {
                if supports_effort {
                    body.insert("reasoning_effort".into(), json!(effort));
                }
            }
        }
    }
}

/// Pick the reasoning field name to replay for an assistant message.
fn reasoning_field_for(msg: &Message) -> String {
    for block in &msg.content {
        if let ContentBlock::Thinking {
            signature: Some(sig),
            ..
        } = block
        {
            if sig == "reasoning" || sig == "reasoning_content" || sig == "reasoning_text" {
                return sig.clone();
            }
        }
    }
    "reasoning_content".to_string()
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
    let parts: Vec<Value> = msg
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(json!({"type": "text", "text": text})),
            ContentBlock::Image { mime_type, data } => Some(json!({
                "type": "image_url",
                "image_url": {"url": format!("data:{mime_type};base64,{data}")}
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

/// Normalize an OpenAI `finish_reason`.
pub fn map_finish_reason(reason: &str) -> String {
    match reason {
        "stop" => "stop",
        "length" => "length",
        "tool_calls" | "function_call" => "tool_use",
        "content_filter" => "content_filter",
        other => other,
    }
    .to_string()
}

/// Parse a usage object from either chunk-level `usage`, `choice.usage` or the
/// non-streaming envelope. Handles OpenAI (`prompt_tokens_details.cached_tokens`),
/// DeepSeek (`prompt_cache_hit_tokens`) and cache-write details.
pub fn parse_usage(usage: &Value) -> Option<StreamEvent> {
    if !usage.is_object() {
        return None;
    }
    let prompt = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let completion = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let details = usage.get("prompt_tokens_details");
    let cache_read = details
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|v| v.as_u64())
        .or_else(|| {
            usage
                .get("prompt_cache_hit_tokens")
                .and_then(|v| v.as_u64())
        })
        .unwrap_or(0);
    // Only count explicit cache-write fields (`cache_write_tokens` /
    // `cache_creation_input_tokens`). DeepSeek's `prompt_cache_miss_tokens` is
    // uncached input, NOT a cache-write surcharge.
    let cache_write = details
        .and_then(|d| d.get("cache_write_tokens"))
        .and_then(|v| v.as_u64())
        .or_else(|| {
            usage
                .get("cache_creation_input_tokens")
                .and_then(|v| v.as_u64())
        })
        .unwrap_or(0);
    // `prompt_tokens` includes cached tokens; keep the buckets disjoint.
    let input = prompt.saturating_sub(cache_read.saturating_add(cache_write));
    Some(StreamEvent::Usage {
        input_tokens: input,
        output_tokens: completion,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
    })
}

/// One in-flight tool call being assembled from `delta.tool_calls`.
#[derive(Debug, Clone)]
struct PendingToolCall {
    /// Position in the `tool_calls` array (the provider's `index`).
    index: usize,
    id: String,
    name: String,
    args: String,
}

/// Streaming parser for the OpenAI Chat Completions SSE protocol.
#[derive(Debug, Default)]
pub struct CompletionsStreamParser {
    tools: Vec<PendingToolCall>,
    open_tools: Vec<usize>, // indices into `tools`
    finish_reason: Option<String>,
    usage: Option<StreamEvent>,
    saw_done_sentinel: bool,
    error: Option<String>,
    reasoning_field: Option<String>,
}

impl CompletionsStreamParser {
    /// Create a parser. The provider hint is kept for symmetry with the other
    /// protocols; the Chat Completions wire format is identical across providers.
    pub fn new(provider: impl Into<String>) -> Self {
        let _ = provider.into();
        Self::default()
    }

    /// The reasoning field name observed on the wire (`reasoning_content` for
    /// DeepSeek/Qwen, `reasoning` for other gateways), when any delta carried one.
    pub fn reasoning_field(&self) -> Option<&str> {
        self.reasoning_field.as_deref()
    }

    fn open_or_get_tool(
        &mut self,
        index: usize,
        id: Option<&str>,
        name: Option<&str>,
    ) -> &mut PendingToolCall {
        let existing = self.tools.iter().position(|t| t.index == index);
        let pos = match existing {
            Some(p) => p,
            None => {
                self.tools.push(PendingToolCall {
                    index,
                    id: String::new(),
                    name: String::new(),
                    args: String::new(),
                });
                self.tools.len() - 1
            }
        };
        if let Some(id) = id {
            if !id.is_empty() && self.tools[pos].id.is_empty() {
                self.tools[pos].id = id.to_string();
            }
        }
        if let Some(name) = name {
            if !name.is_empty() && self.tools[pos].name.is_empty() {
                self.tools[pos].name = name.to_string();
            }
        }
        &mut self.tools[pos]
    }

    fn finalize_tools(&mut self, out: &mut Vec<StreamEvent>) {
        let mut tools = std::mem::take(&mut self.tools);
        tools.sort_by_key(|t| t.index);
        self.open_tools.clear();
        for tool in tools {
            let mut args = tool.args.trim().to_string();
            if args.is_empty() {
                args = "{}".to_string();
            }
            let arguments = serde_json::from_str(&args).unwrap_or_else(|_| json!({"_raw": args}));
            out.push(StreamEvent::ToolCallEnd {
                id: tool.id,
                name: tool.name,
                arguments,
            });
        }
    }
}

impl StreamParser for CompletionsStreamParser {
    fn parse(&mut self, event: &SseEvent) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        if event.is_done_sentinel() {
            self.saw_done_sentinel = true;
            return out;
        }
        let Some(chunk) = event.json() else {
            return out;
        };
        // Some gateways return a top-level `error` object instead of usage.
        if let Some(err) = chunk.get("error") {
            if !err.is_null() {
                let msg = err
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("provider returned an error");
                self.error = Some(msg.to_string());
                return out;
            }
        }

        if let Some(usage) = chunk.get("usage").filter(|u| u.is_object()) {
            if let Some(ev) = parse_usage(usage) {
                self.usage = Some(ev);
            }
        }

        let Some(choice) = chunk
            .get("choices")
            .and_then(|c| c.as_array())
            .and_then(|a| a.first())
        else {
            return out;
        };

        // Moonshot and friends put usage on the choice.
        if chunk.get("usage").map(|u| u.is_null()).unwrap_or(true) {
            if let Some(usage) = choice.get("usage").filter(|u| u.is_object()) {
                if let Some(ev) = parse_usage(usage) {
                    self.usage = Some(ev);
                }
            }
        }

        if let Some(reason) = choice.get("finish_reason").and_then(|v| v.as_str()) {
            if !reason.is_empty() {
                self.finish_reason = Some(map_finish_reason(reason));
            }
        }

        if let Some(delta) = choice.get("delta") {
            if let Some(text) = delta.get("content").and_then(|v| v.as_str()) {
                if !text.is_empty() {
                    out.push(StreamEvent::TextDelta {
                        delta: text.to_string(),
                    });
                }
            }

            // Reasoning: the first non-empty alias wins so providers that send
            // both `reasoning_content` and `reasoning` are not duplicated.
            let mut found: Option<(&str, &str)> = None;
            for field in ["reasoning_content", "reasoning", "reasoning_text"] {
                if let Some(v) = delta.get(field).and_then(|v| v.as_str()) {
                    if !v.is_empty() {
                        found = Some((field, v));
                        break;
                    }
                }
            }
            if let Some((field, text)) = found {
                if self.reasoning_field.is_none() {
                    self.reasoning_field = Some(field.to_string());
                }
                out.push(StreamEvent::ThinkingDelta {
                    delta: text.to_string(),
                });
            }

            if let Some(tool_calls) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                for tc in tool_calls {
                    let index = tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                    let id = tc.get("id").and_then(|v| v.as_str());
                    let function = tc.get("function");
                    let name = function
                        .and_then(|f| f.get("name"))
                        .and_then(|v| v.as_str());
                    let args_delta = function
                        .and_then(|f| f.get("arguments"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let was_open = self.open_tools.contains(&index);
                    let tool = self.open_or_get_tool(index, id, name);
                    let tool_id = tool.id.clone();
                    let tool_name = tool.name.clone();
                    tool.args.push_str(args_delta);
                    if !was_open && (!tool_id.is_empty() || !tool_name.is_empty()) {
                        self.open_tools.push(index);
                        out.push(StreamEvent::ToolCallStart {
                            id: tool_id.clone(),
                            name: tool_name,
                        });
                    }
                    if !args_delta.is_empty() && !tool_id.is_empty() {
                        out.push(StreamEvent::ToolCallDelta {
                            id: tool_id,
                            delta: args_delta.to_string(),
                        });
                    }
                }
            }
        }
        out
    }

    fn finish(&mut self) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        if let Some(message) = self.error.take() {
            out.push(StreamEvent::Error {
                message,
                retryable: false,
            });
            return out;
        }
        self.finalize_tools(&mut out);
        if let Some(usage) = self.usage.take() {
            out.push(usage);
        }
        match self.finish_reason.clone() {
            Some(reason) => out.push(StreamEvent::Done {
                stop_reason: reason,
            }),
            None if self.saw_done_sentinel => out.push(StreamEvent::Error {
                message: "chat completion stream ended without finish_reason".to_string(),
                retryable: true,
            }),
            None => out.push(StreamEvent::Error {
                message: "chat completion stream ended without finish_reason".to_string(),
                retryable: true,
            }),
        }
        out
    }
}

/// Convenience constructor.
pub fn parser() -> CompletionsStreamParser {
    CompletionsStreamParser::new("")
}

/// True when the model uses Anthropic-style `cache_control: {"type":"ephemeral"}`
/// blocks over an OpenAI-compatible Chat Completions endpoint (e.g. OpenRouter
/// Anthropic models or explicit `compat.cacheControlFormat = "anthropic"`).
pub fn uses_anthropic_cache_control(req: &CompletionRequest) -> bool {
    if let Some(fmt) = req
        .model
        .compat
        .get("cacheControlFormat")
        .and_then(Value::as_str)
    {
        return fmt == "anthropic";
    }
    req.model.provider.as_str() == "openrouter" && req.model.id.starts_with("anthropic/")
}

fn attach_cache_control_to_message(msg: &mut Value) -> bool {
    let cc = json!({"type": "ephemeral"});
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
    if let Some(parts) = content.as_array_mut() {
        for part in parts.iter_mut().rev() {
            if part.get("type").and_then(Value::as_str) == Some("text") {
                part["cache_control"] = cc;
                return true;
            }
        }
    }
    false
}

fn apply_anthropic_cache_control(messages: &mut [Value], tools: Option<&mut [Value]>) {
    // 1. First system / developer message.
    for msg in messages.iter_mut() {
        let role = msg.get("role").and_then(Value::as_str);
        if matches!(role, Some("system" | "developer")) && attach_cache_control_to_message(msg) {
            break;
        }
    }
    // 2. Last tool definition.
    if let Some(tools) = tools {
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = json!({"type": "ephemeral"});
        }
    }
    // 3. Last conversation message (user / assistant / tool).
    for msg in messages.iter_mut().rev() {
        let role = msg.get("role").and_then(Value::as_str);
        if matches!(role, Some("user" | "assistant" | "tool"))
            && attach_cache_control_to_message(msg)
        {
            break;
        }
    }
}

/// Whether the model advertises support for prompt caching at all (used to
/// decide on `prompt_cache_key`).
pub fn supports_prompt_cache(req: &CompletionRequest) -> bool {
    req.model.base_url.contains("api.openai.com")
        || crate::proto::compat_bool(&req.model.compat, "supportsLongCacheRetention", false)
}

/// Build the DeepSeek-style `prompt_cache_key` (session affinity) when the
/// endpoint supports it.
pub fn prompt_cache_key(req: &CompletionRequest) -> Option<String> {
    if !supports_prompt_cache(req) {
        return None;
    }
    let session = req.session_id.as_deref()?.trim();
    if session.is_empty() {
        None
    } else {
        Some(session.chars().take(64).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::decode_sse;
    use porcupine_core::{Model, ThinkingLevel, ToolDefinition, ToolRisk};

    fn model(provider: &str, overrides: Value) -> Model {
        let mut base = json!({
            "id": "deepseek-v4-flash",
            "name": "DeepSeek V4 Flash",
            "provider": provider,
            "api": "openai-completions",
            "baseUrl": "https://opencode.ai/zen/go/v1",
            "reasoning": true,
            "input": ["text"],
            "cost": {"input": 0.15, "output": 0.6, "cacheRead": 0.003, "cacheWrite": 0},
            "contextWindow": 1000000,
            "maxTokens": 384000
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
            max_tokens: Some(2048),
            temperature: Some(0.3),
            thinking_level: ThinkingLevel::Off,
            session_id: None,
            cache_breakpoints: true,
        }
    }

    #[test]
    fn body_basics() {
        let body = build_body(&request(model(
            "openai",
            json!({"id": "gpt-5", "baseUrl": "https://api.openai.com/v1"}),
        )));
        assert_eq!(body["model"], "gpt-5");
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert_eq!(body["max_completion_tokens"], 2048);
        assert_eq!(body["temperature"], 0.3);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(
            body["messages"][1],
            json!({"role": "user", "content": "hello"})
        );
    }

    #[test]
    fn body_tools_use_function_envelope() {
        let body = build_body(&request(model("openai", json!({}))));
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "read");
        assert_eq!(tools[0]["function"]["parameters"]["type"], "object");
        assert_eq!(
            tools[0]["function"]["parameters"]["required"],
            json!(["path"])
        );
    }

    #[test]
    fn body_uses_max_tokens_field_when_configured() {
        let body = build_body(&request(model(
            "opencode-go",
            json!({"compat": {"maxTokensField": "max_tokens"}}),
        )));
        assert_eq!(body["max_tokens"], 2048);
        assert!(body.get("max_completion_tokens").is_none());
    }

    #[test]
    fn body_store_only_when_compat_supports_it() {
        // Default: the field is omitted entirely.
        let body = build_body(&request(model("openai", json!({"id": "gpt-5"}))));
        assert!(body.get("store").is_none(), "{body}");

        // `supportsStore: false` also omits it.
        let body = build_body(&request(model(
            "together",
            json!({"compat": {"supportsStore": false}}),
        )));
        assert!(body.get("store").is_none(), "{body}");

        // `supportsStore: true` sends `store: false` (stateless request).
        let body = build_body(&request(model(
            "together",
            json!({"compat": {"supportsStore": true}}),
        )));
        assert_eq!(body["store"], false);

        // snake_case spelling is accepted too.
        let body = build_body(&request(model(
            "together",
            json!({"compat": {"supports_store": true}}),
        )));
        assert_eq!(body["store"], false);
    }

    #[test]
    fn body_max_tokens_field_and_thinking_format_accept_snake_case() {
        let body = build_body(&request(model(
            "together",
            json!({"compat": {"max_tokens_field": "max_tokens"}}),
        )));
        assert_eq!(body["max_tokens"], 2048);
        assert!(body.get("max_completion_tokens").is_none());

        let mut req = request(model(
            "deepseek",
            json!({"compat": {"thinking_format": "deepseek", "supports_reasoning_effort": false}}),
        ));
        req.thinking_level = ThinkingLevel::High;
        let body = build_body(&req);
        assert_eq!(body["thinking"], json!({"type": "enabled"}));
        assert!(
            body.get("reasoning_effort").is_none(),
            "supports_reasoning_effort=false must suppress reasoning_effort: {body}"
        );
    }

    #[test]
    fn body_developer_role_when_supported() {
        let body = build_body(&request(model(
            "openrouter",
            json!({"compat": {"supportsDeveloperRole": true}}),
        )));
        assert_eq!(body["messages"][0]["role"], "developer");
        let body = build_body(&request(model(
            "openrouter",
            json!({"compat": {"supportsDeveloperRole": false}}),
        )));
        assert_eq!(body["messages"][0]["role"], "system");
    }

    #[test]
    fn body_deepseek_thinking_format() {
        let mut req = request(model(
            "opencode-go",
            json!({"compat": {"thinkingFormat": "deepseek", "supportsReasoningEffort": true}}),
        ));
        req.thinking_level = ThinkingLevel::High;
        let body = build_body(&req);
        assert_eq!(body["thinking"], json!({"type": "enabled"}));
        assert_eq!(body["reasoning_effort"], "high");

        req.thinking_level = ThinkingLevel::Off;
        let body = build_body(&req);
        assert_eq!(body["thinking"], json!({"type": "disabled"}));
    }

    #[test]
    fn body_qwen_thinking_format() {
        let mut req = request(model(
            "qwen-token-plan",
            json!({"compat": {"thinkingFormat": "qwen", "supportsReasoningEffort": false}}),
        ));
        req.thinking_level = ThinkingLevel::Medium;
        let body = build_body(&req);
        assert_eq!(body["enable_thinking"], true);
        assert!(body.get("reasoning_effort").is_none());
        req.thinking_level = ThinkingLevel::Off;
        let body = build_body(&req);
        assert_eq!(body["enable_thinking"], false);
    }

    #[test]
    fn body_openai_style_reasoning_effort() {
        let mut req = request(model("openai", json!({"id": "gpt-5", "compat": {}})));
        req.thinking_level = ThinkingLevel::Low;
        let body = build_body(&req);
        assert_eq!(body["reasoning_effort"], "low");
    }

    #[test]
    fn body_non_reasoning_model_has_no_thinking_fields() {
        let mut req = request(model("openai", json!({"reasoning": false})));
        req.thinking_level = ThinkingLevel::High;
        let body = build_body(&req);
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("thinking").is_none());
        assert!(body.get("enable_thinking").is_none());
    }

    #[test]
    fn parse_usage_deepseek_miss_is_uncached_input_not_cache_write() {
        let usage = json!({
            "prompt_tokens": 10_000,
            "completion_tokens": 500,
            "prompt_cache_hit_tokens": 8_500,
            "prompt_cache_miss_tokens": 1_500
        });
        let ev = parse_usage(&usage).expect("usage event");
        match ev {
            StreamEvent::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
            } => {
                assert_eq!(cache_read_tokens, 8_500);
                assert_eq!(cache_write_tokens, 0);
                assert_eq!(input_tokens, 1_500);
                assert_eq!(output_tokens, 500);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn body_assistant_thinking_replayed_with_signature_field() {
        let mut req = request(model(
            "opencode-go",
            json!({"compat": {"requiresReasoningContentOnAssistantMessages": true}}),
        ));
        req.messages = vec![
            Message::assistant(vec![
                ContentBlock::Thinking {
                    thinking: "step by step".into(),
                    signature: Some("reasoning_content".into()),
                    redacted: None,
                },
                ContentBlock::text("answer"),
            ]),
            Message::user("next"),
        ];
        let body = build_body(&req);
        let assistant = &body["messages"][1];
        assert_eq!(assistant["role"], "assistant");
        assert_eq!(assistant["reasoning_content"], "step by step");
        assert_eq!(assistant["content"], "answer");
    }

    #[test]
    fn body_requires_reasoning_content_adds_empty_field() {
        let mut req = request(model(
            "opencode-go",
            json!({"compat": {"requiresReasoningContentOnAssistantMessages": true}}),
        ));
        req.messages = vec![
            Message::assistant(vec![ContentBlock::text("hi")]),
            Message::user("next"),
        ];
        let body = build_body(&req);
        assert_eq!(body["messages"][1]["reasoning_content"], "");
    }

    #[test]
    fn body_assistant_tool_calls_and_tool_results() {
        let mut req = request(model("openai", json!({})));
        req.messages = vec![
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
        let assistant = &body["messages"][1];
        assert_eq!(assistant["tool_calls"][0]["id"], "call_1");
        assert_eq!(assistant["tool_calls"][0]["type"], "function");
        assert_eq!(assistant["tool_calls"][0]["function"]["name"], "read");
        assert_eq!(
            assistant["tool_calls"][0]["function"]["arguments"],
            "{\"path\":\"a.txt\"}"
        );
        let tool = &body["messages"][2];
        assert_eq!(tool["role"], "tool");
        assert_eq!(tool["tool_call_id"], "call_1");
        assert_eq!(tool["content"], "contents");
    }

    #[test]
    fn body_user_images_use_image_url_parts() {
        let mut req = request(model("openai", json!({})));
        req.messages = vec![Message::new(
            Role::User,
            vec![
                ContentBlock::text("describe"),
                ContentBlock::image("image/jpeg", "AAAA"),
            ],
        )];
        let body = build_body(&req);
        let content = &body["messages"][1]["content"];
        assert_eq!(content[0], json!({"type": "text", "text": "describe"}));
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(
            content[1]["image_url"]["url"],
            "data:image/jpeg;base64,AAAA"
        );
    }

    #[test]
    fn prompt_cache_key_only_for_openai_host() {
        let mut req = request(model(
            "openai",
            json!({"baseUrl": "https://api.openai.com/v1"}),
        ));
        req.session_id = Some("sess-1".into());
        assert_eq!(prompt_cache_key(&req).as_deref(), Some("sess-1"));
        req.model.base_url = "https://opencode.ai/zen/go/v1".into();
        assert!(prompt_cache_key(&req).is_none());
    }

    fn parse_all(sse: &str) -> Vec<StreamEvent> {
        let mut parser = CompletionsStreamParser::new("test");
        let mut events = Vec::new();
        for ev in decode_sse(sse) {
            events.extend(parser.parse(&ev));
        }
        events.extend(parser.finish());
        events
    }

    const GOLDEN_STREAM: &str = "\
data: {\"id\":\"chatcmpl-123\",\"object\":\"chat.completion.chunk\",\"created\":1730000000,\"model\":\"deepseek-v4-flash\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}

data: {\"id\":\"chatcmpl-123\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"We need to read\"},\"finish_reason\":null}]}

data: {\"id\":\"chatcmpl-123\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\" the file first.\"},\"finish_reason\":null}]}

data: {\"id\":\"chatcmpl-123\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"I'll \"},\"finish_reason\":null}]}

data: {\"id\":\"chatcmpl-123\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"read it.\"},\"finish_reason\":null}]}

data: {\"id\":\"chatcmpl-123\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_abc\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}

data: {\"id\":\"chatcmpl-123\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\"}}]},\"finish_reason\":null}]}

data: {\"id\":\"chatcmpl-123\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"notes.txt\\\"}\"}}]},\"finish_reason\":null}]}

data: {\"id\":\"chatcmpl-123\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}

data: {\"id\":\"chatcmpl-123\",\"choices\":[],\"usage\":{\"prompt_tokens\":1200,\"completion_tokens\":75,\"total_tokens\":1275,\"prompt_tokens_details\":{\"cached_tokens\":1000}}}

data: [DONE]

";

    #[test]
    fn golden_stream_text_reasoning_tool_and_usage() {
        let events = parse_all(GOLDEN_STREAM);
        let text: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::TextDelta { delta } => Some(delta.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "I'll read it.");
        let thinking: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ThinkingDelta { delta } => Some(delta.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(thinking, "We need to read the file first.");

        assert!(events.iter().any(|e| matches!(e, StreamEvent::ToolCallStart { id, name } if id == "call_abc" && name == "read")));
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
        // 1200 prompt tokens include 1000 cached.
        assert_eq!(usage, (200, 75, 1000, 0));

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
    fn golden_stream_chunk_boundary_agnostic() {
        use crate::sse::SseDecoder;
        let whole = parse_all(GOLDEN_STREAM);
        let mut decoder = SseDecoder::new();
        let mut parser = CompletionsStreamParser::new("test");
        let mut events = Vec::new();
        // Feed in 13-char slices (mid-JSON, mid-line).
        let chars: Vec<char> = GOLDEN_STREAM.chars().collect();
        for slice in chars.chunks(13) {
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
    fn parallel_tool_calls_finalize_in_index_order() {
        let sse = "\
data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_b\",\"function\":{\"name\":\"grep\",\"arguments\":\"{\\\"pattern\\\":\\\"x\\\"}\"}}]}}]}

data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a\\\"}\"}}]}}]}

data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}

data: [DONE]

";
        let events = parse_all(sse);
        let ends: Vec<(String, String)> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCallEnd { id, name, .. } => Some((id.clone(), name.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            ends,
            vec![
                ("call_a".to_string(), "read".to_string()),
                ("call_b".to_string(), "grep".to_string())
            ]
        );
    }

    #[test]
    fn reasoning_alias_is_not_duplicated() {
        let sse = "\
data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"a\",\"reasoning\":\"a\"}}]}

data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"b\"}}]}

data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}

data: [DONE]

";
        let events = parse_all(sse);
        let thinking: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ThinkingDelta { delta } => Some(delta.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(thinking, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn usage_from_choice_level_and_deepseek_cache_fields() {
        let sse = "\
data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\",\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":5,\"prompt_cache_hit_tokens\":80,\"prompt_cache_miss_tokens\":20}}]}

data: [DONE]

";
        let events = parse_all(sse);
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
            .unwrap();
        assert_eq!(usage, (20, 5, 80, 0));
    }

    #[test]
    fn stream_without_finish_reason_is_retryable_error() {
        let sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\ndata: [DONE]\n\n";
        let events = parse_all(sse);
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Error { retryable: true, message } if message.contains("finish_reason")
        )));
    }

    #[test]
    fn top_level_error_object_is_surfaced() {
        let sse = "data: {\"error\":{\"message\":\"model not found\",\"type\":\"invalid_request_error\"}}\n\n";
        let events = parse_all(sse);
        assert!(events.iter().any(
            |e| matches!(e, StreamEvent::Error { message, .. } if message == "model not found")
        ));
    }

    #[test]
    fn finish_reason_mapping() {
        assert_eq!(map_finish_reason("stop"), "stop");
        assert_eq!(map_finish_reason("length"), "length");
        assert_eq!(map_finish_reason("tool_calls"), "tool_use");
        assert_eq!(map_finish_reason("function_call"), "tool_use");
        assert_eq!(map_finish_reason("content_filter"), "content_filter");
    }
}
