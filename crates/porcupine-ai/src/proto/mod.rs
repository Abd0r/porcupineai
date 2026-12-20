//! Wire-protocol implementations.
//!
//! Each protocol module exposes two pure functions:
//!
//! * `build_body(&CompletionRequest) -> serde_json::Value` — the JSON request body.
//! * `StreamParser::new(...)` — a stateful parser consuming SSE events and
//!   emitting [`porcupine_core::StreamEvent`]s.
//!
//! Keeping both sides pure makes the golden tests trivial: recorded SSE
//! strings go in, normalized events come out, with no network involved.

pub mod anthropic_messages;
pub mod google_genai;
pub mod openai_completions;
pub mod openai_responses;

use porcupine_core::{CompletionRequest, Message, ThinkingLevel, ToolDefinition};

/// Round an `f32` to the shortest decimal that round-trips to the same value,
/// so `0.2f32` serializes as `0.2` and not `0.20000000298023224`.
pub(crate) trait RoundF32 {
    fn round2(&self) -> f64;
}

impl RoundF32 for f32 {
    fn round2(&self) -> f64 {
        // `f32`'s shortest round-trip representation is its Display form.
        self.to_string().parse::<f64>().unwrap_or(*self as f64)
    }
}

fn or_empty_object(v: &serde_json::Value) -> serde_json::Value {
    if v.is_object() {
        v.clone()
    } else {
        serde_json::json!({})
    }
}

fn arguments_to_json(args: &serde_json::Value) -> serde_json::Value {
    or_empty_object(args)
}

/// Flatten a message's text blocks into a single string.
fn joined_text(msg: &Message) -> String {
    msg.text()
}

/// Common shape for protocol stream parsers. `parse` consumes one SSE event
/// and returns the normalized events it produced; `finish` flushes any
/// buffered state at end-of-stream.
pub trait StreamParser: Send {
    fn parse(&mut self, event: &crate::sse::SseEvent) -> Vec<porcupine_core::StreamEvent>;
    fn finish(&mut self) -> Vec<porcupine_core::StreamEvent>;
}

/// Camel-case key of a provider compat flag. Catalog JSON uses camelCase, but
/// a hand-written override may use snake_case, so both are accepted.
fn compat_key(camel: &str) -> String {
    let mut out = String::with_capacity(camel.len() + 4);
    for ch in camel.chars() {
        if ch.is_uppercase() {
            out.push('_');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Raw `compat.<flag>` lookup (camelCase first, then snake_case).
fn compat_value<'a>(compat: &'a serde_json::Value, flag: &str) -> Option<&'a serde_json::Value> {
    compat.get(flag).or_else(|| {
        let snake = compat_key(flag);
        compat.get(&snake)
    })
}

/// Boolean compat flag with a default.
pub fn compat_bool(compat: &serde_json::Value, flag: &str, default: bool) -> bool {
    compat_value(compat, flag)
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

/// String compat flag with a default.
pub fn compat_str<'a>(compat: &'a serde_json::Value, flag: &str, default: &'a str) -> &'a str {
    compat_value(compat, flag)
        .and_then(|v| v.as_str())
        .unwrap_or(default)
}

/// `compat.supportsStore`: whether the provider accepts the OpenAI `store`
/// request field. Default `false` — nothing is sent unless the catalog enables
/// it (mirrors `if (compat.supportsStore) { params.store = false; }` in
/// `packages/ai/src/api/openai-completions.ts`).
///
/// The value sent is always `false`: the engine never asks a provider to retain
/// a conversation server-side.
pub fn supports_store(compat: &serde_json::Value) -> bool {
    compat_bool(compat, "supportsStore", false)
}

/// `compat.supportsDeveloperRole`: `developer` vs `system` role. Default is
/// per-api: completions defaults to `false`, responses to `true` (see
/// `OpenAICompletionsCompat` / `OpenAIResponsesCompat` in
/// `packages/ai/src/types.ts`).
pub fn supports_developer_role(compat: &serde_json::Value, default: bool) -> bool {
    compat_bool(compat, "supportsDeveloperRole", default)
}

/// `compat.maxTokensField`: which output-cap field to send
/// (`"max_completion_tokens"` | `"max_tokens"`). Defaults to
/// `max_completion_tokens`, per `OpenAICompletionsCompat`.
pub fn max_tokens_field(compat: &serde_json::Value) -> &str {
    compat_str(compat, "maxTokensField", "max_completion_tokens")
}

/// `compat.thinkingFormat`: provider reasoning payload shape. Default `"openai"`.
pub fn thinking_format(compat: &serde_json::Value) -> &str {
    compat_str(compat, "thinkingFormat", "openai")
}

/// `compat.forceAdaptiveThinking`: Anthropic adaptive thinking
/// (`thinking.type: "adaptive"` + `output_config.effort`). Default `false`.
pub fn force_adaptive_thinking(compat: &serde_json::Value) -> bool {
    compat_bool(compat, "forceAdaptiveThinking", false)
}

/// Reasoning hint derived from the model catalog entry.
#[derive(Debug, Clone, PartialEq)]
pub struct ReasoningHint {
    pub level: ThinkingLevel,
    /// `compat.forceAdaptiveThinking == true`
    pub adaptive: bool,
    /// Raw value from `thinkingLevelMap[level]`, if any.
    pub mapped: Option<serde_json::Value>,
    /// `thinkingLevelMap.off` is present and null (model cannot turn thinking off).
    pub off_disabled: bool,
}

impl ReasoningHint {
    pub fn from_request(req: &CompletionRequest) -> Self {
        let level = req.thinking_level;
        let adaptive = force_adaptive_thinking(&req.model.compat);
        let map = &req.model.thinking_level_map;
        let mapped = map.get(level.as_str()).cloned();
        let off_disabled = map.get("off").map(|v| v.is_null()).unwrap_or(false);
        Self {
            level,
            adaptive,
            mapped,
            off_disabled,
        }
    }

    /// The effort string to send, resolving the catalog map first.
    pub fn effort(&self) -> Option<String> {
        if !self.level.is_enabled() {
            return None;
        }
        match &self.mapped {
            Some(serde_json::Value::String(s)) => Some(s.clone()),
            Some(serde_json::Value::Null) => None,
            _ => Some(self.level.as_str().to_string()),
        }
    }

    pub fn enabled(&self) -> bool {
        self.level.is_enabled()
    }
}

/// Does the model support tools at all (catalog says yes for all known models)?
pub fn tool_definitions_as_json(
    tools: &[ToolDefinition],
    map: fn(&ToolDefinition) -> serde_json::Value,
) -> Vec<serde_json::Value> {
    debug_assert!(
        tools.is_empty() || tools.iter().all(|t| !t.name.is_empty()),
        "tool names must be non-empty"
    );
    tools.iter().map(map).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compat_helpers_read_camel_and_snake_case() {
        let compat = serde_json::json!({
            "supportsStore": true,
            "supports_developer_role": true,
            "maxTokensField": "max_tokens",
            "thinking_format": "deepseek",
            "forceAdaptiveThinking": true,
            "supportsReasoningEffort": false,
        });
        assert!(supports_store(&compat));
        assert!(supports_developer_role(&compat, false));
        assert_eq!(max_tokens_field(&compat), "max_tokens");
        assert_eq!(thinking_format(&compat), "deepseek");
        assert!(force_adaptive_thinking(&compat));
        assert!(!compat_bool(&compat, "supportsReasoningEffort", true));

        // Empty / missing values fall back to the documented defaults.
        let empty = serde_json::json!({});
        assert!(!supports_store(&empty));
        assert!(!supports_developer_role(&empty, false));
        assert!(supports_developer_role(&empty, true));
        assert_eq!(max_tokens_field(&empty), "max_completion_tokens");
        assert_eq!(thinking_format(&empty), "openai");
        assert!(!force_adaptive_thinking(&empty));
        assert!(compat_bool(&empty, "supportsReasoningEffort", true));
        assert_eq!(compat_str(&empty, "nope", "fallback"), "fallback");

        // A wrong-typed value is ignored rather than coerced.
        let weird = serde_json::json!({"supportsStore": "yes", "maxTokensField": 7});
        assert!(!supports_store(&weird));
        assert_eq!(max_tokens_field(&weird), "max_completion_tokens");
    }

    #[test]
    fn compat_key_converts_camel_case_to_snake_case() {
        assert_eq!(compat_key("supportsStore"), "supports_store");
        assert_eq!(compat_key("maxTokensField"), "max_tokens_field");
        assert_eq!(compat_key("thinkingFormat"), "thinking_format");
        assert_eq!(compat_key("plain"), "plain");
    }

    #[test]
    fn reasoning_hint_resolves_catalog_map() {
        use porcupine_core::{Model, ProviderId, WireApi};
        let model = Model {
            id: "m".into(),
            name: "M".into(),
            provider: ProviderId::new("anthropic"),
            api: WireApi::AnthropicMessages,
            base_url: "https://api.anthropic.com".into(),
            reasoning: true,
            input: vec!["text".into()],
            cost: Default::default(),
            context_window: 200_000,
            max_tokens: Some(8192),
            thinking_level_map: serde_json::json!({"max": "max", "off": null}),
            compat: serde_json::json!({"forceAdaptiveThinking": true}),
        };
        let req = porcupine_core::CompletionRequest {
            model,
            system: None,
            messages: vec![],
            tools: vec![],
            max_tokens: None,
            temperature: None,
            thinking_level: ThinkingLevel::Max,
            session_id: None,
            cache_breakpoints: true,
        };
        let hint = ReasoningHint::from_request(&req);
        assert!(hint.adaptive);
        assert!(hint.off_disabled);
        assert_eq!(hint.effort().as_deref(), Some("max"));
        assert!(hint.enabled());

        let mut off_req = req.clone();
        off_req.thinking_level = ThinkingLevel::Off;
        let off_hint = ReasoningHint::from_request(&off_req);
        assert!(!off_hint.enabled());
        assert!(off_hint.effort().is_none());
    }
}
