//! Streaming LLM provider engine for `porcupine-rs`.
//!
//! * [`ModelCatalog`] — the data-driven model catalog embedded from `data/*.json`
//!   (or loaded from a user directory).
//! * [`AiProvider`] — a [`porcupine_core::Provider`] speaking four wire
//!   protocols:
//!   - `anthropic-messages` (prompt caching, extended/adaptive thinking)
//!   - `openai-completions` (DeepSeek/Qwen reasoning fields, streamed tool calls)
//!   - `openai-responses` (reasoning items, function calls)
//!   - `google-genai` (Gemini streaming, thought parts, function calls)
//! * Mandatory OpenCode attribution (`x-opencode-session`, `x-opencode-client`)
//!   for the `opencode`/`opencode-go` providers and any `opencode.ai` host.
//! * Retries with exponential backoff on 429/5xx and transport failures, with
//!   normalized errors that never contain secrets.

pub mod attribution;
pub mod catalog;
pub mod proto;
pub mod provider;
pub mod sse;
pub mod transport;

pub use attribution::{
    attribution_headers, is_opencode_host, is_opencode_provider, requires_attribution,
    OPENCODE_CLIENT, OPENCODE_CLIENT_HEADER, OPENCODE_SESSION_HEADER,
};
pub use catalog::ModelCatalog;
pub use provider::{AiProvider, ProviderConfig, RequestPlan};
pub use sse::{decode_sse, SseDecoder, SseEvent};
pub use transport::{backoff_delay, is_retryable_status, redact_secrets, RetryPolicy};

#[cfg(test)]
mod mock_server_tests;
