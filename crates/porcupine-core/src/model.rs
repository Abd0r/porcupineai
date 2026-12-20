use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Provider identifier, e.g. `anthropic`, `openai`, `opencode-go`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(transparent)]
pub struct ProviderId(pub String);

impl ProviderId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for ProviderId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl From<String> for ProviderId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

/// Canonical wire protocols supported by the streaming engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WireApi {
    #[serde(
        rename = "anthropic-messages",
        alias = "anthropic",
        alias = "anthropic_messages"
    )]
    AnthropicMessages,
    #[serde(
        rename = "openai-completions",
        alias = "openai-completion",
        alias = "openai_completions",
        alias = "openai-chat-completions",
        alias = "mistral-conversations"
    )]
    OpenAiCompletions,
    #[serde(
        rename = "openai-responses",
        alias = "openai_responses",
        alias = "openai-codex-responses",
        alias = "azure-openai-responses"
    )]
    OpenAiResponses,
    #[serde(
        rename = "google-genai",
        alias = "google-generative-ai",
        alias = "google_generative_ai",
        alias = "gemini",
        alias = "google-vertex"
    )]
    GoogleGenAi,
}

impl WireApi {
    pub fn as_str(&self) -> &'static str {
        match self {
            WireApi::AnthropicMessages => "anthropic-messages",
            WireApi::OpenAiCompletions => "openai-completions",
            WireApi::OpenAiResponses => "openai-responses",
            WireApi::GoogleGenAi => "google-genai",
        }
    }

    pub fn from_wire_name(s: &str) -> Option<Self> {
        match s {
            "anthropic-messages" | "anthropic" => Some(WireApi::AnthropicMessages),
            "openai-completions"
            | "openai-completion"
            | "openai-chat-completions"
            | "mistral-conversations" => Some(WireApi::OpenAiCompletions),
            "openai-responses" | "openai-codex-responses" | "azure-openai-responses" => {
                Some(WireApi::OpenAiResponses)
            }
            "google-genai" | "google-generative-ai" | "gemini" | "google-vertex" => {
                Some(WireApi::GoogleGenAi)
            }
            _ => None,
        }
    }
}

impl fmt::Display for WireApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WireApi {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        WireApi::from_wire_name(s).ok_or_else(|| format!("unsupported wire api: {s}"))
    }
}

/// Per-million-token pricing in USD.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelCost {
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    #[serde(default, rename = "cacheRead", alias = "cache_read")]
    pub cache_read: f64,
    #[serde(default, rename = "cacheWrite", alias = "cache_write")]
    pub cache_write: f64,
}

impl ModelCost {
    /// Cost in USD for one request's token usage.
    pub fn cost_usd(&self, usage: &crate::stream::Usage) -> f64 {
        (usage.input_tokens as f64 * self.input
            + usage.output_tokens as f64 * self.output
            + usage.cache_read_tokens as f64 * self.cache_read
            + usage.cache_write_tokens as f64 * self.cache_write)
            / 1_000_000.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    #[default]
    Medium,
    High,
    #[serde(rename = "xhigh", alias = "x-high")]
    XHigh,
    Max,
}

impl ThinkingLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            ThinkingLevel::Off => "off",
            ThinkingLevel::Minimal => "minimal",
            ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
            ThinkingLevel::XHigh => "xhigh",
            ThinkingLevel::Max => "max",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "disabled" => Some(ThinkingLevel::Off),
            "minimal" | "min" => Some(ThinkingLevel::Minimal),
            "low" => Some(ThinkingLevel::Low),
            "medium" | "med" => Some(ThinkingLevel::Medium),
            "high" => Some(ThinkingLevel::High),
            "xhigh" | "x-high" | "extra-high" => Some(ThinkingLevel::XHigh),
            "max" | "maximum" => Some(ThinkingLevel::Max),
            _ => None,
        }
    }

    pub fn is_enabled(&self) -> bool {
        !matches!(self, ThinkingLevel::Off)
    }

    /// Rough token budget hint (None when thinking is off).
    pub fn token_budget(&self) -> Option<u64> {
        match self {
            ThinkingLevel::Off => None,
            ThinkingLevel::Minimal => Some(1024),
            ThinkingLevel::Low => Some(2048),
            ThinkingLevel::Medium => Some(8192),
            ThinkingLevel::High => Some(16384),
            ThinkingLevel::XHigh => Some(32768),
            ThinkingLevel::Max => Some(65536),
        }
    }

    pub fn cycle(&self) -> Self {
        match self {
            ThinkingLevel::Off => ThinkingLevel::Minimal,
            ThinkingLevel::Minimal => ThinkingLevel::Low,
            ThinkingLevel::Low => ThinkingLevel::Medium,
            ThinkingLevel::Medium => ThinkingLevel::High,
            ThinkingLevel::High => ThinkingLevel::XHigh,
            ThinkingLevel::XHigh => ThinkingLevel::Max,
            ThinkingLevel::Max => ThinkingLevel::Off,
        }
    }
}

impl fmt::Display for ThinkingLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ThinkingLevel {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        ThinkingLevel::parse(s).ok_or_else(|| format!("invalid thinking level: {s}"))
    }
}

/// A model entry from the data-driven catalog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub provider: ProviderId,
    pub api: WireApi,
    #[serde(default, alias = "base_url")]
    pub base_url: String,
    #[serde(default)]
    pub reasoning: bool,
    /// Input modalities, e.g. `["text", "image"]`.
    #[serde(default)]
    pub input: Vec<String>,
    #[serde(default)]
    pub cost: ModelCost,
    #[serde(default, alias = "context_window")]
    pub context_window: u64,
    #[serde(default, alias = "max_tokens")]
    pub max_tokens: Option<u64>,
    /// Optional level mapping from the TS provider data (e.g. adaptive thinking).
    #[serde(default, rename = "thinkingLevelMap", alias = "thinking_level_map")]
    pub thinking_level_map: serde_json::Value,
    #[serde(default)]
    pub compat: serde_json::Value,
}

impl Model {
    pub fn supports_images(&self) -> bool {
        self.input.iter().any(|m| m.eq_ignore_ascii_case("image"))
    }

    pub fn supports_tools(&self) -> bool {
        true
    }

    /// `provider/id` unique reference.
    pub fn full_ref(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }

    pub fn display_name(&self) -> &str {
        if self.name.is_empty() {
            &self.id
        } else {
            &self.name
        }
    }

    pub fn effective_max_tokens(&self) -> u64 {
        self.max_tokens
            .filter(|v| *v > 0)
            .unwrap_or(crate::DEFAULT_MAX_TOKENS)
    }

    /// The reasoning levels this model actually supports, derived from
    /// `reasoning`, `thinkingLevelMap`, and `compat.supportsReasoningEffort`.
    /// Always returns at least one level in ascending display order.
    pub fn supported_thinking_levels(&self) -> Vec<ThinkingLevel> {
        if !self.reasoning {
            return vec![ThinkingLevel::Off];
        }
        let map = self.thinking_level_map.as_object();
        let has_map = map.is_some_and(|m| !m.is_empty());
        let no_effort = self
            .compat
            .get("supportsReasoningEffort")
            .and_then(|v| v.as_bool())
            == Some(false);
        if !has_map && no_effort {
            return vec![ThinkingLevel::Off, ThinkingLevel::High];
        }
        const ALL: [ThinkingLevel; 7] = [
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::XHigh,
            ThinkingLevel::Max,
        ];
        let mut out = Vec::with_capacity(ALL.len());
        for level in ALL {
            let entry = map.and_then(|m| m.get(level.as_str()));
            let include = match entry {
                Some(v) => !v.is_null(),
                None => matches!(
                    level,
                    ThinkingLevel::Off
                        | ThinkingLevel::Low
                        | ThinkingLevel::Medium
                        | ThinkingLevel::High
                ),
            };
            if include {
                out.push(level);
            }
        }
        if out.is_empty() {
            out.push(ThinkingLevel::Medium);
        }
        out
    }

    /// Return `level` if supported by this model, otherwise the nearest
    /// supported level (preferring the lower tier on exact ties).
    pub fn clamp_thinking_level(&self, level: ThinkingLevel) -> ThinkingLevel {
        let supported = self.supported_thinking_levels();
        if supported.contains(&level) {
            return level;
        }
        let rank = |l: ThinkingLevel| -> u8 {
            match l {
                ThinkingLevel::Off => 0,
                ThinkingLevel::Minimal => 1,
                ThinkingLevel::Low => 2,
                ThinkingLevel::Medium => 3,
                ThinkingLevel::High => 4,
                ThinkingLevel::XHigh => 5,
                ThinkingLevel::Max => 6,
            }
        };
        let target = rank(level);
        supported
            .into_iter()
            .min_by_key(|l| (rank(*l).abs_diff(target), rank(*l)))
            .unwrap_or(ThinkingLevel::Off)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_model(
        reasoning: bool,
        thinking_level_map: serde_json::Value,
        compat: serde_json::Value,
    ) -> Model {
        Model {
            id: "test".into(),
            name: "Test".into(),
            provider: ProviderId::new("openai"),
            api: WireApi::OpenAiCompletions,
            base_url: String::new(),
            reasoning,
            input: vec!["text".into()],
            cost: ModelCost::default(),
            context_window: 128_000,
            max_tokens: None,
            thinking_level_map,
            compat,
        }
    }

    #[test]
    fn non_reasoning_model_only_supports_off() {
        let m = sample_model(false, serde_json::Value::Null, serde_json::Value::Null);
        assert_eq!(m.supported_thinking_levels(), vec![ThinkingLevel::Off]);
        assert_eq!(
            m.clamp_thinking_level(ThinkingLevel::High),
            ThinkingLevel::Off
        );
    }

    #[test]
    fn reasoning_model_honors_thinking_level_map() {
        let m = sample_model(
            true,
            json!({"off": null, "xhigh": "xhigh", "max": "max"}),
            serde_json::Value::Null,
        );
        assert_eq!(
            m.supported_thinking_levels(),
            vec![
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::XHigh,
                ThinkingLevel::Max,
            ]
        );
        assert_eq!(
            m.clamp_thinking_level(ThinkingLevel::Off),
            ThinkingLevel::Low
        );
        assert_eq!(
            m.clamp_thinking_level(ThinkingLevel::XHigh),
            ThinkingLevel::XHigh
        );

        let ds = sample_model(
            true,
            json!({"minimal": null, "low": null, "medium": null, "high": "high", "max": "max"}),
            json!({"supportsReasoningEffort": false}),
        );
        assert_eq!(
            ds.supported_thinking_levels(),
            vec![ThinkingLevel::Off, ThinkingLevel::High, ThinkingLevel::Max]
        );
        assert_eq!(
            ds.clamp_thinking_level(ThinkingLevel::Medium),
            ThinkingLevel::High
        );
    }

    #[test]
    fn standard_and_binary_reasoning_models() {
        let std_m = sample_model(true, serde_json::Value::Null, serde_json::Value::Null);
        assert_eq!(
            std_m.supported_thinking_levels(),
            vec![
                ThinkingLevel::Off,
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
            ]
        );
        assert_eq!(
            std_m.clamp_thinking_level(ThinkingLevel::Max),
            ThinkingLevel::High
        );

        let bin_m = sample_model(
            true,
            serde_json::Value::Null,
            json!({"supportsReasoningEffort": false}),
        );
        assert_eq!(
            bin_m.supported_thinking_levels(),
            vec![ThinkingLevel::Off, ThinkingLevel::High]
        );
    }
}
