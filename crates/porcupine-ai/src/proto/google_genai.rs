//! Google Gemini (`POST {base}/v1beta/models/{model}:streamGenerateContent?alt=sse&key=...`).
//!
//! Converts messages into `contents` (parts: `text`, `inlineData`,
//! `functionCall`, `functionResponse`), sends `systemInstruction`,
//! `tools: [{functionDeclarations: [...]}]` and `generationConfig`
//! (`maxOutputTokens`, `temperature`, `thinkingConfig`). Parses
//! `candidates[0].content.parts` (including `thought: true` parts and
//! `functionCall` parts), `usageMetadata` and `finishReason`.

use crate::proto::{arguments_to_json, ReasoningHint, RoundF32, StreamParser};
use crate::sse::SseEvent;
use porcupine_core::{CompletionRequest, ContentBlock, Role, StreamEvent};
use serde_json::{json, Map, Value};

/// Build the request body.
pub fn build_body(req: &CompletionRequest) -> Value {
    let mut body = Map::new();
    if let Some(system) = req.system.as_ref().filter(|s| !s.trim().is_empty()) {
        body.insert(
            "systemInstruction".into(),
            json!({"parts": [{"text": system}]}),
        );
    }
    body.insert("contents".into(), Value::Array(convert_contents(req)));

    if !req.tools.is_empty() {
        let declarations: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                let params = if t.parameters.is_object() {
                    t.parameters.clone()
                } else {
                    json!({"type": "object", "properties": {}})
                };
                json!({
                    "name": t.name,
                    "description": t.description,
                    "parameters": params,
                })
            })
            .collect();
        body.insert(
            "tools".into(),
            json!([{"functionDeclarations": declarations}]),
        );
    }

    let mut generation = Map::new();
    if let Some(max_tokens) = req.max_tokens.filter(|t| *t > 0) {
        generation.insert("maxOutputTokens".into(), json!(max_tokens));
    }
    if let Some(temp) = req.temperature {
        generation.insert("temperature".into(), json!(temp.round2()));
    }
    if req.model.reasoning {
        let hint = ReasoningHint::from_request(req);
        if hint.enabled() {
            let mut cfg = Map::new();
            cfg.insert("includeThoughts".into(), json!(true));
            let mapped = hint
                .mapped
                .as_ref()
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            match mapped.as_deref() {
                Some(level) => {
                    cfg.insert("thinkingLevel".into(), json!(level));
                }
                None => {
                    if let Some(budget) = req.thinking_level.token_budget() {
                        cfg.insert("thinkingBudget".into(), json!(budget));
                    }
                }
            }
            generation.insert("thinkingConfig".into(), Value::Object(cfg));
        } else if !hint.off_disabled {
            generation.insert("thinkingConfig".into(), json!({"thinkingBudget": 0}));
        }
    }
    if !generation.is_empty() {
        body.insert("generationConfig".into(), Value::Object(generation));
    }

    Value::Object(body)
}

fn convert_contents(req: &CompletionRequest) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut pending_tool_parts: Vec<Value> = Vec::new();
    let flush_tools = |pending: &mut Vec<Value>, out: &mut Vec<Value>| {
        if !pending.is_empty() {
            out.push(json!({"role": "user", "parts": std::mem::take(pending)}));
        }
    };

    for msg in &req.messages {
        match msg.role {
            Role::System => {
                flush_tools(&mut pending_tool_parts, &mut out);
                let text = msg.text();
                if !text.trim().is_empty() {
                    out.push(json!({"role": "user", "parts": [{"text": text}]}));
                }
            }
            Role::User => {
                flush_tools(&mut pending_tool_parts, &mut out);
                let mut parts = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text } => {
                            if !text.is_empty() {
                                parts.push(json!({"text": text}));
                            }
                        }
                        ContentBlock::Image { mime_type, data } => {
                            parts
                                .push(json!({"inlineData": {"mimeType": mime_type, "data": data}}));
                        }
                        ContentBlock::ToolResult {
                            tool_call_id,
                            tool_name,
                            content,
                            ..
                        } => {
                            let name = tool_name.clone().unwrap_or_else(|| tool_call_id.clone());
                            parts.push(json!({
                                "functionResponse": {
                                    "name": name,
                                    "response": {"result": content}
                                }
                            }));
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    out.push(json!({"role": "user", "parts": parts}));
                }
            }
            Role::Assistant => {
                flush_tools(&mut pending_tool_parts, &mut out);
                let mut parts = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text } => {
                            if !text.trim().is_empty() {
                                parts.push(json!({"text": text}));
                            }
                        }
                        ContentBlock::Thinking {
                            thinking,
                            signature,
                            redacted,
                        } => {
                            if redacted == &Some(true) {
                                continue;
                            }
                            if thinking.trim().is_empty() {
                                continue;
                            }
                            let mut part = json!({"text": thinking, "thought": true});
                            if let Some(sig) = signature {
                                if !sig.trim().is_empty() {
                                    part["thoughtSignature"] = json!(sig);
                                }
                            }
                            parts.push(part);
                        }
                        ContentBlock::ToolCall {
                            name, arguments, ..
                        } => {
                            parts.push(json!({
                                "functionCall": {"name": name, "args": arguments_to_json(arguments)},
                            }));
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    out.push(json!({"role": "model", "parts": parts}));
                }
            }
            Role::Tool => {
                for block in &msg.content {
                    if let ContentBlock::ToolResult {
                        tool_call_id,
                        tool_name,
                        content,
                        ..
                    } = block
                    {
                        let name = tool_name.clone().unwrap_or_else(|| tool_call_id.clone());
                        pending_tool_parts.push(json!({
                            "functionResponse": {
                                "name": name,
                                "response": {"result": content}
                            }
                        }));
                    }
                }
            }
        }
    }
    flush_tools(&mut pending_tool_parts, &mut out);
    out
}

/// Map a Gemini `finishReason`.
pub fn map_finish_reason(reason: &str) -> String {
    match reason {
        "STOP" => "stop",
        "MAX_TOKENS" => "length",
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" => "content_filter",
        "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" => "tool_use",
        other => other,
    }
    .to_string()
}

/// Streaming parser for Gemini `streamGenerateContent?alt=sse`.
#[derive(Debug, Default)]
pub struct GoogleStreamParser {
    tool_counter: u64,
    saw_finish: bool,
    stop_reason: Option<String>,
    saw_tool_call: bool,
    /// Latest `usageMetadata`, emitted at end of stream (earlier chunks carry
    /// partial output-token counts).
    usage: Option<StreamEvent>,
    error: Option<String>,
}

impl GoogleStreamParser {
    pub fn new() -> Self {
        Self::default()
    }
}

impl StreamParser for GoogleStreamParser {
    fn parse(&mut self, event: &SseEvent) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        if event.is_done_sentinel() {
            return out;
        }
        let Some(chunk) = event.json() else {
            return out;
        };
        // Gemini sometimes wraps failures in a top-level `error` object.
        if let Some(err) = chunk.get("error") {
            if !err.is_null() {
                let message = err
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("google-genai error")
                    .to_string();
                self.error = Some(message);
                return out;
            }
        }

        if let Some(candidate) = chunk
            .get("candidates")
            .and_then(|c| c.as_array())
            .and_then(|a| a.first())
        {
            if let Some(parts) = candidate
                .get("content")
                .and_then(|c| c.get("parts"))
                .and_then(|p| p.as_array())
            {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                        let is_thought = part
                            .get("thought")
                            .and_then(|t| t.as_bool())
                            .unwrap_or(false);
                        if !text.is_empty() {
                            if is_thought {
                                out.push(StreamEvent::ThinkingDelta {
                                    delta: text.to_string(),
                                });
                            } else {
                                out.push(StreamEvent::TextDelta {
                                    delta: text.to_string(),
                                });
                            }
                        }
                    }
                    if let Some(call) = part.get("functionCall") {
                        self.tool_counter += 1;
                        let name = call
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let provided_id = call.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let id = if provided_id.is_empty() {
                            format!("call_{}_{}", name, self.tool_counter)
                        } else {
                            provided_id.to_string()
                        };
                        let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                        let args = arguments_to_json(&args);
                        self.saw_tool_call = true;
                        out.push(StreamEvent::ToolCallStart {
                            id: id.clone(),
                            name: name.clone(),
                        });
                        let args_text =
                            serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
                        out.push(StreamEvent::ToolCallDelta {
                            id: id.clone(),
                            delta: args_text,
                        });
                        out.push(StreamEvent::ToolCallEnd {
                            id,
                            name,
                            arguments: args,
                        });
                    }
                }
            }
            if let Some(reason) = candidate.get("finishReason").and_then(|v| v.as_str()) {
                if !reason.is_empty() {
                    self.saw_finish = true;
                    let mapped = map_finish_reason(reason);
                    self.stop_reason = Some(if mapped == "stop" && self.saw_tool_call {
                        "tool_use".to_string()
                    } else {
                        mapped
                    });
                }
            }
        }

        if let Some(usage) = chunk.get("usageMetadata") {
            if usage.is_object() {
                let prompt = usage
                    .get("promptTokenCount")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let cached = usage
                    .get("cachedContentTokenCount")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let candidates = usage
                    .get("candidatesTokenCount")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let thoughts = usage
                    .get("thoughtsTokenCount")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                // Cached prompt tokens are reported separately, so subtract them
                // from the fresh input bucket. On the Gemini API `candidatesTokenCount`
                // and `thoughtsTokenCount` are disjoint output buckets.
                self.usage = Some(StreamEvent::Usage {
                    input_tokens: prompt.saturating_sub(cached),
                    output_tokens: candidates.saturating_add(thoughts),
                    cache_read_tokens: cached,
                    cache_write_tokens: 0,
                });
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
        if let Some(usage) = self.usage.take() {
            out.push(usage);
        }
        if let Some(reason) = self.stop_reason.take() {
            out.push(StreamEvent::Done {
                stop_reason: reason,
            });
        } else if self.saw_tool_call {
            out.push(StreamEvent::Done {
                stop_reason: "tool_use".to_string(),
            });
        } else if self.saw_finish {
            out.push(StreamEvent::Done {
                stop_reason: "stop".to_string(),
            });
        } else {
            out.push(StreamEvent::Error {
                message: "google-genai stream ended without a finishReason".to_string(),
                retryable: true,
            });
        }
        out
    }
}

/// Convenience constructor.
pub fn parser() -> GoogleStreamParser {
    GoogleStreamParser::new()
}

/// Build the full streaming URL.
pub fn stream_url(base_url: &str, model_id: &str, api_key: &str) -> String {
    let base = base_url.trim_end_matches('/');
    // A base URL may already include the version segment (`.../v1beta`).
    let with_version = if base.ends_with("/v1beta") || base.contains("/v1beta/") {
        base.to_string()
    } else {
        format!("{base}/v1beta")
    };
    format!("{with_version}/models/{model_id}:streamGenerateContent?alt=sse&key={api_key}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::decode_sse;
    use porcupine_core::{Message, Model, ThinkingLevel, ToolDefinition, ToolRisk};

    fn model(overrides: Value) -> Model {
        let mut base = json!({
            "id": "gemini-2.5-pro",
            "name": "Gemini 2.5 Pro",
            "provider": "google",
            "api": "google-genai",
            "baseUrl": "https://generativelanguage.googleapis.com/v1beta",
            "reasoning": true,
            "input": ["text", "image"],
            "cost": {"input": 1.25, "output": 10.0, "cacheRead": 0.125, "cacheWrite": 0},
            "contextWindow": 1048576,
            "maxTokens": 65536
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
            max_tokens: Some(8192),
            temperature: Some(0.4),
            thinking_level: ThinkingLevel::Off,
            session_id: None,
            cache_breakpoints: true,
        }
    }

    #[test]
    fn body_structure() {
        let body = build_body(&request(model(json!({}))));
        assert_eq!(
            body["systemInstruction"]["parts"][0]["text"],
            "You are Porcupine."
        );
        assert_eq!(body["contents"][0]["role"], "user");
        assert_eq!(body["contents"][0]["parts"][0]["text"], "hello");
        assert_eq!(body["tools"][0]["functionDeclarations"][0]["name"], "read");
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["parameters"]["type"],
            "object"
        );
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 8192);
        assert_eq!(body["generationConfig"]["temperature"], 0.4);
    }

    #[test]
    fn body_thinking_config_with_budget() {
        let mut req = request(model(json!({})));
        req.thinking_level = ThinkingLevel::High;
        let body = build_body(&req);
        let cfg = &body["generationConfig"]["thinkingConfig"];
        assert_eq!(cfg["includeThoughts"], true);
        assert_eq!(cfg["thinkingBudget"], 16384);
        assert!(cfg.get("thinkingLevel").is_none());
    }

    #[test]
    fn body_thinking_config_prefers_mapped_level() {
        let mut req = request(model(json!({"thinkingLevelMap": {"high": "HIGH"}})));
        req.thinking_level = ThinkingLevel::High;
        let body = build_body(&req);
        let cfg = &body["generationConfig"]["thinkingConfig"];
        assert_eq!(cfg["thinkingLevel"], "HIGH");
        assert!(cfg.get("thinkingBudget").is_none());
    }

    #[test]
    fn body_thinking_disabled() {
        let mut req = request(model(json!({})));
        req.thinking_level = ThinkingLevel::Off;
        let body = build_body(&req);
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            0
        );
    }

    #[test]
    fn body_non_reasoning_model_has_no_thinking_config() {
        let mut req = request(model(json!({"reasoning": false})));
        req.thinking_level = ThinkingLevel::High;
        let body = build_body(&req);
        assert!(body["generationConfig"].get("thinkingConfig").is_none());
    }

    #[test]
    fn body_function_call_and_response() {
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
        let contents = body["contents"].as_array().unwrap();
        let model_turn = contents.iter().find(|c| c["role"] == "model").unwrap();
        assert_eq!(model_turn["parts"][0]["functionCall"]["name"], "read");
        assert_eq!(
            model_turn["parts"][0]["functionCall"]["args"]["path"],
            "a.txt"
        );
        let tool_turn = contents
            .iter()
            .find(|c| c["parts"][0].get("functionResponse").is_some())
            .unwrap();
        assert_eq!(tool_turn["role"], "user");
        assert_eq!(tool_turn["parts"][0]["functionResponse"]["name"], "read");
        assert_eq!(
            tool_turn["parts"][0]["functionResponse"]["response"]["result"],
            "contents"
        );
    }

    #[test]
    fn body_inline_data_for_images() {
        let mut req = request(model(json!({})));
        req.messages = vec![Message::new(
            Role::User,
            vec![
                ContentBlock::text("look"),
                ContentBlock::image("image/png", "AAAA"),
            ],
        )];
        let body = build_body(&req);
        let parts = body["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(parts[1]["inlineData"]["mimeType"], "image/png");
        assert_eq!(parts[1]["inlineData"]["data"], "AAAA");
    }

    #[test]
    fn body_assistant_thinking_replayed_as_thought_part() {
        let mut req = request(model(json!({})));
        req.messages = vec![Message::assistant(vec![
            ContentBlock::Thinking {
                thinking: "thinking hard".into(),
                signature: Some("sig".into()),
                redacted: None,
            },
            ContentBlock::text("answer"),
        ])];
        let body = build_body(&req);
        let parts = body["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(parts[0]["thought"], true);
        assert_eq!(parts[0]["text"], "thinking hard");
        assert_eq!(parts[0]["thoughtSignature"], "sig");
        assert_eq!(parts[1]["text"], "answer");
    }

    #[test]
    fn stream_url_shape() {
        let url = stream_url(
            "https://generativelanguage.googleapis.com/v1beta",
            "gemini-2.5-pro",
            "KEY123",
        );
        assert_eq!(
            url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse&key=KEY123"
        );
        let url = stream_url("https://opencode.ai/zen/v1", "gemini-3-flash", "KEY");
        assert_eq!(
            url,
            "https://opencode.ai/zen/v1/v1beta/models/gemini-3-flash:streamGenerateContent?alt=sse&key=KEY"
        );
        let url = stream_url("https://example.test/", "m", "k");
        assert!(url.starts_with("https://example.test/v1beta/models/m:streamGenerateContent"));
    }

    fn parse_all(sse: &str) -> Vec<StreamEvent> {
        let mut parser = GoogleStreamParser::new();
        let mut events = Vec::new();
        for ev in decode_sse(sse) {
            events.extend(parser.parse(&ev));
        }
        events.extend(parser.finish());
        events
    }

    const GOLDEN_STREAM: &str = "\
data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Let me think about \",\"thought\":true}]},\"index\":0}],\"usageMetadata\":{\"promptTokenCount\":100,\"candidatesTokenCount\":1,\"totalTokenCount\":101}}

data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"this request.\",\"thought\":true}]},\"index\":0}]}

data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Here is \"}]},\"index\":0}]}

data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"the answer.\"}]},\"index\":0}]}

data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"read\",\"args\":{\"path\":\"notes.txt\"}}}]},\"finishReason\":\"STOP\",\"index\":0}],\"usageMetadata\":{\"promptTokenCount\":100,\"candidatesTokenCount\":40,\"cachedContentTokenCount\":60,\"totalTokenCount\":140}}

";
    #[test]
    fn golden_google_stream() {
        let events = parse_all(GOLDEN_STREAM);

        let text: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::TextDelta { delta } => Some(delta.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Here is the answer.");

        let thinking: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ThinkingDelta { delta } => Some(delta.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(thinking, "Let me think about this request.");

        // Function call: generated id, start -> delta -> end
        let start = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::ToolCallStart { id, name } => Some((id.clone(), name.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(start.1, "read");
        assert!(start.0.starts_with("call_read_"), "{}", start.0);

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
        assert_eq!(end.0, start.0);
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
            .unwrap();
        // promptTokenCount 100 includes 60 cached.
        assert_eq!(usage, (40, 40, 60, 0));

        let done = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Done { stop_reason } => Some(stop_reason.clone()),
                _ => None,
            })
            .unwrap();
        // A finishReason of STOP with a function call present maps to tool_use.
        assert_eq!(done, "tool_use");
    }

    #[test]
    fn golden_stream_chunk_boundary_agnostic() {
        use crate::sse::SseDecoder;
        let whole = parse_all(GOLDEN_STREAM);
        let mut decoder = SseDecoder::new();
        let mut parser = GoogleStreamParser::new();
        let mut events = Vec::new();
        let chars: Vec<char> = GOLDEN_STREAM.chars().collect();
        for slice in chars.chunks(9) {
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
    fn finish_reason_mapping() {
        assert_eq!(map_finish_reason("STOP"), "stop");
        assert_eq!(map_finish_reason("MAX_TOKENS"), "length");
        assert_eq!(map_finish_reason("SAFETY"), "content_filter");
        assert_eq!(map_finish_reason("MALFORMED_FUNCTION_CALL"), "tool_use");
    }

    #[test]
    fn text_only_stream_stops_cleanly() {
        let sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]},\"finishReason\":\"STOP\"}]}\n\n";
        let events = parse_all(sse);
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::TextDelta { delta } if delta == "hi")));
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::Done { stop_reason } if stop_reason == "stop")));
    }

    #[test]
    fn max_tokens_finish_maps_to_length() {
        let sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"cut\"}]},\"finishReason\":\"MAX_TOKENS\"}]}\n\n";
        let events = parse_all(sse);
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::Done { stop_reason } if stop_reason == "length")));
    }

    #[test]
    fn error_object_is_surfaced() {
        let sse = "data: {\"error\":{\"code\":400,\"message\":\"API key not valid\"}}\n\n";
        let events = parse_all(sse);
        assert!(events.iter().any(
            |e| matches!(e, StreamEvent::Error { message, .. } if message == "API key not valid")
        ));
    }

    #[test]
    fn stream_without_finish_reason_is_retryable_error() {
        let sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"partial\"}]}}]}\n\n";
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
    fn function_call_with_provided_id_keeps_it() {
        let sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"call_xyz\",\"name\":\"grep\",\"args\":{\"pattern\":\"a\"}}}]},\"finishReason\":\"STOP\"}]}\n\n";
        let events = parse_all(sse);
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::ToolCallStart { id, .. } if id == "call_xyz")));
        let end = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::ToolCallEnd { id, arguments, .. } => {
                    Some((id.clone(), arguments.clone()))
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(end.0, "call_xyz");
        assert_eq!(end.1, json!({"pattern": "a"}));
    }
}
