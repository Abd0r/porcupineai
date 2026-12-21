//! The `AiProvider` HTTP engine.
//!
//! One `reqwest::Client` is shared across requests. Each `stream()` call:
//!
//! 1. resolves base URL + API key,
//! 2. builds the protocol-specific request body ([`crate::proto`]),
//! 3. sends the request with retries + exponential backoff on 429/5xx and
//!    transport errors,
//! 4. spawns a task that reads the SSE byte stream, feeds a
//!    [`crate::sse::SseDecoder`], and forwards protocol events to the caller's
//!    channel.

use crate::attribution::attribution_headers;
use crate::catalog::ModelCatalog;
use crate::proto::anthropic_messages::{self, AnthropicStreamParser};
use crate::proto::google_genai::{self, GoogleStreamParser};
use crate::proto::openai_completions::{self, CompletionsStreamParser};
use crate::proto::openai_responses::{self, ResponsesStreamParser};
use crate::proto::StreamParser;
use crate::sse::SseDecoder;
use crate::transport::{
    backoff_delay, http_error, is_retryable_status, jitter_from_clock, normalize_error_message,
    transport_error, RetryPolicy,
};
use async_trait::async_trait;
use porcupine_core::{
    CompletionRequest, Model, PorcupineError, Provider, Result, StreamEvent, WireApi,
};
use serde_json::Value;
use std::time::Duration;
use tokio::sync::mpsc;

/// Default request timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
/// Default number of retries after the initial attempt.
pub const DEFAULT_MAX_RETRIES: u32 = 3;
/// Default `User-Agent` for outbound requests.
pub const DEFAULT_USER_AGENT: &str = "porcupine-rs/0.1";
/// Upper bound for a server-requested `Retry-After` delay (milliseconds).
/// A larger value is clamped so a broken or hostile header cannot stall a
/// turn indefinitely.
pub const MAX_RETRY_AFTER_MS: u64 = 60_000;

/// Marker embedded in a provider error message when the upstream sent a
/// `Retry-After` header and the transport will not sleep on it itself (e.g.
/// retries exhausted, or retries owned by the caller). An outer retry loop can
/// read it back to honour the server-requested delay. Matches the constant in
/// `porcupine_agent::resilience`.
const RETRY_AFTER_MARKER: &str = "[retry-after-ms=";

/// Render the `Retry-After` marker for `ms`.
fn retry_after_hint(ms: u64) -> String {
    format!("{RETRY_AFTER_MARKER}{ms}]")
}

/// Parse a `Retry-After` header value into milliseconds.
///
/// Supports delta-seconds (`"2"`, `"1.5"`) and RFC 7231 HTTP-dates
/// (`"Wed, 21 Oct 2015 07:28:00 GMT"`). Returns `None` when the value is not
/// understood, letting the caller fall back to exponential backoff.
pub fn parse_retry_after_ms(value: &str) -> Option<u64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs.saturating_mul(1000));
    }
    if let Ok(secs) = trimmed.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            return Some((secs * 1000.0) as u64);
        }
        return None;
    }
    let when = chrono::DateTime::parse_from_rfc2822(trimmed).ok()?;
    let now = chrono::Utc::now();
    let delta = when.with_timezone(&chrono::Utc) - now;
    let ms = delta.num_milliseconds();
    if ms <= 0 {
        Some(0)
    } else {
        Some(ms as u64)
    }
}

/// Runtime configuration for [`AiProvider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfig {
    /// Explicit API key (overrides the environment fallback).
    pub api_key: Option<String>,
    /// Explicit base URL (overrides the model catalog entry).
    pub base_url_override: Option<String>,
    /// Stable runtime session id used by OpenCode attribution. Generated from
    /// a UUID when `None`.
    pub runtime_session_id: Option<String>,
    /// HTTP timeout in seconds (default 120).
    pub timeout_secs: u64,
    /// Retries after the first attempt (default 3).
    pub max_retries: u32,
    /// Optional `User-Agent` override.
    pub user_agent: Option<String>,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            base_url_override: None,
            runtime_session_id: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            max_retries: DEFAULT_MAX_RETRIES,
            user_agent: None,
        }
    }
}

impl ProviderConfig {
    /// Builder: set the API key.
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    /// Builder: set the base URL override.
    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url_override = Some(url.into());
        self
    }

    /// Builder: set the runtime session id.
    pub fn with_session_id(mut self, id: impl Into<String>) -> Self {
        self.runtime_session_id = Some(id.into());
        self
    }

    /// Builder: set the timeout.
    pub fn with_timeout_secs(mut self, secs: u64) -> Self {
        self.timeout_secs = secs;
        self
    }

    /// Builder: set the retry count.
    pub fn with_max_retries(mut self, retries: u32) -> Self {
        self.max_retries = retries;
        self
    }
}

/// Environment variables consulted when `config.api_key` is `None`.
pub fn env_var_for_provider(provider: &str) -> Option<&'static str> {
    match provider.trim().to_ascii_lowercase().as_str() {
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "openai" => Some("OPENAI_API_KEY"),
        "opencode" | "opencode-go" => Some("OPENCODE_API_KEY"),
        "xai" => Some("XAI_API_KEY"),
        "openrouter" => Some("OPENROUTER_API_KEY"),
        "deepseek" => Some("DEEPSEEK_API_KEY"),
        "groq" => Some("GROQ_API_KEY"),
        "mistral" => Some("MISTRAL_API_KEY"),
        _ => None,
    }
}

fn read_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Resolve the API key: explicit config first, then provider env fallback.
///
/// "google" accepts either `GEMINI_API_KEY` or `GOOGLE_API_KEY`.
pub fn resolve_api_key(config: &ProviderConfig, provider: &str) -> Result<String> {
    if let Some(key) = config.api_key.as_ref().filter(|k| !k.trim().is_empty()) {
        return Ok(key.trim().to_string());
    }
    let provider_lc = provider.trim().to_ascii_lowercase();
    if provider_lc == "google" {
        if let Some(k) = read_env("GEMINI_API_KEY").or_else(|| read_env("GOOGLE_API_KEY")) {
            return Ok(k);
        }
        return Err(no_key_error(provider));
    }
    if let Some(var) = env_var_for_provider(provider) {
        if let Some(k) = read_env(var) {
            return Ok(k);
        }
    }
    Err(no_key_error(provider))
}

fn no_key_error(provider: &str) -> PorcupineError {
    let hint = match provider.trim().to_ascii_lowercase().as_str() {
        "google" => "GEMINI_API_KEY or GOOGLE_API_KEY".to_string(),
        other => env_var_for_provider(other)
            .map(|v| v.to_string())
            .unwrap_or_else(|| format!("{}_API_KEY", other.to_ascii_uppercase())),
    };
    PorcupineError::Auth(format!(
        "no API key configured for provider `{provider}` (set {hint} or run `porcupine-rs login {provider}`)"
    ))
}

/// Ordered candidate base URLs: config override > model > catalog > provider default.
pub fn resolve_base_urls(config: &ProviderConfig, model: &Model) -> Vec<String> {
    fn push(out: &mut Vec<String>, u: &str) {
        let u = u.trim().trim_end_matches('/');
        if !u.is_empty() && !out.iter().any(|e| e == u) {
            out.push(u.to_string());
        }
    }
    let mut out: Vec<String> = Vec::new();
    if let Some(override_url) = config.base_url_override.as_deref() {
        push(&mut out, override_url);
    }
    push(&mut out, &model.base_url);
    if let Some(found) = ModelCatalog::builtin().find(Some(model.provider.as_str()), &model.id) {
        push(&mut out, &found.base_url);
    }
    if out.is_empty() {
        push(
            &mut out,
            provider_default_base_url(model.provider.as_str(), model.api),
        );
    }
    out
}

/// Fallback base URLs for the well-known providers when the catalog is empty.
pub fn provider_default_base_url(provider: &str, api: WireApi) -> &'static str {
    match provider.trim().to_ascii_lowercase().as_str() {
        "anthropic" => "https://api.anthropic.com",
        "openai" => "https://api.openai.com/v1",
        "opencode" | "opencode-go" => "https://opencode.ai/zen",
        "google" => "https://generativelanguage.googleapis.com/v1beta",
        "deepseek" => "https://api.deepseek.com/v1",
        "openrouter" => "https://openrouter.ai/api/v1",
        "xai" => "https://api.x.ai/v1",
        "groq" => "https://api.groq.com/openai/v1",
        "mistral" => "https://api.mistral.ai/v1",
        _ => match api {
            WireApi::AnthropicMessages => "https://api.anthropic.com",
            WireApi::OpenAiCompletions | WireApi::OpenAiResponses => "https://api.openai.com/v1",
            WireApi::GoogleGenAi => "https://generativelanguage.googleapis.com/v1beta",
        },
    }
}

/// Assemble the full endpoint URL for a protocol.
pub fn endpoint_url(base: &str, model: &Model) -> String {
    let base = base.trim_end_matches('/');
    match model.api {
        WireApi::AnthropicMessages => {
            if base.ends_with("/v1/messages") {
                base.to_string()
            } else if base.ends_with("/v1") {
                format!("{base}/messages")
            } else {
                format!("{base}/v1/messages")
            }
        }
        WireApi::OpenAiCompletions => {
            if base.ends_with("/chat/completions") {
                base.to_string()
            } else if model.provider.as_str() == "mistral" && !base.ends_with("/v1") {
                format!("{base}/v1/chat/completions")
            } else {
                format!("{base}/chat/completions")
            }
        }
        WireApi::OpenAiResponses => {
            if base.ends_with("/responses") {
                base.to_string()
            } else if model.provider.as_str() == "openai-codex" {
                format!("{base}/codex/responses")
            } else {
                format!("{base}/responses")
            }
        }
        WireApi::GoogleGenAi => google_genai::stream_url(base, &model.id, ""),
    }
}

/// Build the JSON body for a protocol.
pub fn build_body(request: &CompletionRequest) -> Value {
    match request.model.api {
        WireApi::AnthropicMessages => anthropic_messages::build_body(request),
        WireApi::OpenAiCompletions => openai_completions::build_body(request),
        WireApi::OpenAiResponses => openai_responses::build_body(request),
        WireApi::GoogleGenAi => google_genai::build_body(request),
    }
}

/// Create the stream parser for a protocol.
pub fn make_parser(request: &CompletionRequest) -> Box<dyn StreamParser> {
    match request.model.api {
        WireApi::AnthropicMessages => Box::new(AnthropicStreamParser::new()),
        WireApi::OpenAiCompletions => Box::new(CompletionsStreamParser::new(
            request.model.provider.as_str(),
        )),
        WireApi::OpenAiResponses => Box::new(ResponsesStreamParser::new()),
        WireApi::GoogleGenAi => Box::new(GoogleStreamParser::new()),
    }
}

/// Extract `chatgpt_account_id` from an OpenAI Codex OAuth JWT's
/// `https://api.openai.com/auth` claim.
fn extract_chatgpt_account_id(token: &str) -> Option<String> {
    use base64::Engine as _;
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .ok()?;
    let payload: Value = serde_json::from_slice(&decoded).ok()?;
    payload
        .get("https://api.openai.com/auth")
        .and_then(|c| c.get("chatgpt_account_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Request headers describing the protocol.
pub fn protocol_headers(api: WireApi, api_key: &str) -> Vec<(String, String)> {
    match api {
        WireApi::AnthropicMessages => {
            // Anthropic OAuth tokens (`sk-ant-oat...`) require Bearer auth +
            // the OAuth beta header instead of `x-api-key`.
            if api_key.starts_with("sk-ant-oat") {
                vec![
                    ("authorization".into(), format!("Bearer {api_key}")),
                    (
                        "anthropic-version".into(),
                        anthropic_messages::ANTHROPIC_VERSION.into(),
                    ),
                    (
                        "anthropic-beta".into(),
                        "oauth-2025-04-20,interleaved-thinking-2025-05-14".into(),
                    ),
                    ("content-type".into(), "application/json".into()),
                ]
            } else {
                vec![
                    ("x-api-key".into(), api_key.to_string()),
                    (
                        "anthropic-version".into(),
                        anthropic_messages::ANTHROPIC_VERSION.into(),
                    ),
                    ("content-type".into(), "application/json".into()),
                ]
            }
        }
        WireApi::OpenAiCompletions | WireApi::OpenAiResponses => vec![
            ("authorization".into(), format!("Bearer {api_key}")),
            ("content-type".into(), "application/json".into()),
        ],
        WireApi::GoogleGenAi => vec![("content-type".into(), "application/json".into())],
    }
}

/// The provider runtime.
pub struct AiProvider {
    config: ProviderConfig,
    session_id: String,
    client: reqwest::Client,
    retry: RetryPolicy,
    /// When false, [`AiProvider::stream`] does a single transport attempt and
    /// relies on the caller (the agent runtime's own retry loop) to re-issue
    /// failed steps. [`AiProvider::with_external_retries`] flips this.
    own_retries: bool,
}

impl std::fmt::Debug for AiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiProvider")
            .field("session_id", &self.session_id)
            .field("timeout_secs", &self.config.timeout_secs)
            .field("max_retries", &self.config.max_retries)
            .field("api_key", &self.config.api_key.as_ref().map(|_| "***"))
            .finish()
    }
}

impl AiProvider {
    /// Create a provider, generating a stable runtime session id when the
    /// config did not supply one.
    pub fn new(config: ProviderConfig) -> Self {
        let session_id = config
            .runtime_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let timeout = Duration::from_secs(config.timeout_secs.max(1));
        let user_agent = config
            .user_agent
            .clone()
            .unwrap_or_else(|| DEFAULT_USER_AGENT.to_string());
        let client = reqwest::Client::builder()
            .user_agent(user_agent)
            .connect_timeout(timeout.min(Duration::from_secs(30)))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let retry = RetryPolicy {
            max_retries: config.max_retries,
            ..RetryPolicy::default()
        };
        Self {
            config,
            session_id,
            client,
            retry,
            own_retries: true,
        }
    }

    /// The stable runtime session id (never empty).
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Borrow the provider config.
    pub fn config(&self) -> &ProviderConfig {
        &self.config
    }

    /// Retry policy in effect.
    pub fn retry_policy(&self) -> RetryPolicy {
        self.retry
    }

    /// Hand retry ownership to the caller: `stream()` then makes exactly one
    /// transport attempt instead of retrying 429/5xx/transport failures
    /// internally, so a failure surfaces to the caller's own bounded retry
    /// loop (with its own backoff and cancellation) rather than being retried
    /// twice with doubled delays.
    ///
    /// [`AiProvider::execute`] keeps its single-shot behaviour regardless.
    pub fn with_external_retries(mut self) -> Self {
        self.own_retries = false;
        self
    }

    /// Build the complete request plan (URL, headers, body) for `request`.
    pub fn plan_request(&self, request: &CompletionRequest) -> Result<RequestPlan> {
        let provider = request.model.provider.as_str();
        let api_key = resolve_api_key(&self.config, provider)?;
        let base_urls = resolve_base_urls(&self.config, &request.model);
        let base = base_urls
            .first()
            .cloned()
            .unwrap_or_else(|| provider_default_base_url(provider, request.model.api).to_string());
        let mut url = endpoint_url(&base, &request.model);
        if request.model.api == WireApi::GoogleGenAi {
            // Gemini authenticates via the `key` query parameter.
            let encoded =
                url::form_urlencoded::byte_serialize(api_key.as_bytes()).collect::<String>();
            url = url.replacen("key=", &format!("key={encoded}"), 1);
        }

        let mut headers = protocol_headers(request.model.api, &api_key);
        if provider == "openai-codex" {
            headers.push(("OpenAI-Beta".into(), "responses=experimental".into()));
            headers.push(("accept".into(), "text/event-stream".into()));
            headers.push(("originator".into(), "porcupine".into()));
            if let Some(account_id) = extract_chatgpt_account_id(&api_key) {
                headers.push(("chatgpt-account-id".into(), account_id));
            }
            if let Some(s) = request
                .session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                headers.push(("session-id".into(), s.to_string()));
                headers.push(("x-client-request-id".into(), s.to_string()));
            }
        }
        // OpenCode attribution is mandatory.
        let request_session = request
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        headers.extend(attribution_headers(
            provider,
            &url,
            request_session,
            &self.session_id,
        ));
        if request.model.api == WireApi::AnthropicMessages {
            let is_anthropic_host = crate::attribution::extract_host(&url)
                .to_ascii_lowercase()
                .ends_with("anthropic.com");
            if is_anthropic_host {
                headers.push((
                    "anthropic-dangerous-direct-browser-access".into(),
                    "true".into(),
                ));
            }
        }
        Ok(RequestPlan {
            url,
            headers,
            body: build_body(request),
            api_key,
        })
    }

    async fn send_with_retries(
        &self,
        plan: &RequestPlan,
        provider: &str,
    ) -> Result<reqwest::Response> {
        self.send_with_retry_budget(plan, provider, self.retry.max_retries)
            .await
    }

    async fn send_with_retry_budget(
        &self,
        plan: &RequestPlan,
        provider: &str,
        max_retries: u32,
    ) -> Result<reqwest::Response> {
        let body =
            serde_json::to_vec(&plan.body).map_err(|e| PorcupineError::Json(e.to_string()))?;
        let timeout = Duration::from_secs(self.config.timeout_secs.max(1));
        let mut attempt: u32 = 0;
        loop {
            // Use `HeaderMap::insert` so headers from `plan.headers` override
            // defaults instead of appending duplicates (e.g.
            // `content-type: application/json, application/json`, which
            // chatgpt.com/backend-api/codex/responses rejects with HTTP 400).
            let mut header_map = reqwest::header::HeaderMap::new();
            header_map.insert(
                reqwest::header::ACCEPT,
                reqwest::header::HeaderValue::from_static("text/event-stream"),
            );
            header_map.insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("application/json"),
            );
            for (name, value) in &plan.headers {
                if let (Ok(hname), Ok(hval)) = (
                    reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                    reqwest::header::HeaderValue::from_str(value),
                ) {
                    header_map.insert(hname, hval);
                }
            }
            let builder = self
                .client
                .post(&plan.url)
                .timeout(timeout)
                .headers(header_map)
                .body(body.clone());
            let result = builder.send().await;
            match result {
                Ok(response) => {
                    let status = response.status().as_u16();
                    if response.status().is_success() {
                        return Ok(response);
                    }
                    // Read `Retry-After` before the body consumes the response.
                    let retry_after = response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.trim().to_string());
                    let text = response.text().await.unwrap_or_default();
                    let mut err = http_error(provider, status, &text, Some(&plan.api_key));
                    if attempt < max_retries && is_retryable_status(status) {
                        self.wait_before_retry_after(attempt, retry_after.as_deref())
                            .await;
                        attempt += 1;
                        continue;
                    }
                    // Retries are exhausted (or owned by a caller): keep the
                    // server-requested delay in the error message so an outer
                    // retry loop can still honour `Retry-After`.
                    if let Some(ms) = retry_after.as_deref().and_then(parse_retry_after_ms) {
                        let ms = ms.min(MAX_RETRY_AFTER_MS);
                        if let PorcupineError::Provider { message, .. } = &mut err {
                            message.push(' ');
                            message.push_str(&retry_after_hint(ms));
                        }
                    }
                    return Err(err);
                }
                Err(e) => {
                    let err = transport_error(provider, &e, Some(&plan.api_key));
                    if attempt < max_retries {
                        self.wait_before_retry(attempt).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    }

    async fn wait_before_retry(&self, attempt: u32) {
        let delay = backoff_delay(
            attempt,
            jitter_from_clock(),
            self.retry.base_ms,
            self.retry.cap_ms,
        );
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }

    /// Sleep before a retry after `status`: honour a `Retry-After` header
    /// (delta-seconds, or an HTTP-date) when the server sent one, otherwise
    /// fall back to exponential backoff. The honoured delay is capped at
    /// [`MAX_RETRY_AFTER_MS`] so a malicious/broken header cannot hang a turn.
    async fn wait_before_retry_after(&self, attempt: u32, retry_after: Option<&str>) {
        match retry_after.and_then(parse_retry_after_ms) {
            Some(ms) => {
                let ms = ms.min(MAX_RETRY_AFTER_MS);
                if ms > 0 {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
            }
            None => self.wait_before_retry(attempt).await,
        }
    }

    /// Send the request and return the raw streaming response.
    ///
    /// Public so tests can drive the transport directly.
    pub async fn execute(&self, request: &CompletionRequest) -> Result<reqwest::Response> {
        let plan = self.plan_request(request)?;
        self.send_with_retries(&plan, request.model.provider.as_str())
            .await
    }
}

/// A fully-resolved request, before it hits the wire.
#[derive(Debug, Clone)]
pub struct RequestPlan {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
    /// Never log this field.
    pub api_key: String,
}

impl RequestPlan {
    /// Header value lookup (case-insensitive), for tests.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[async_trait]
impl Provider for AiProvider {
    async fn stream(&self, request: CompletionRequest) -> Result<mpsc::Receiver<StreamEvent>> {
        let provider = request.model.provider.as_str().to_string();
        let plan = self.plan_request(&request)?;
        // Retry ownership: either the transport retries here, or it makes one
        // attempt and the error surfaces (retryable flag intact) to the
        // caller's own retry loop.
        let budget = if self.own_retries {
            self.retry.max_retries
        } else {
            0
        };
        let response = self
            .send_with_retry_budget(&plan, &provider, budget)
            .await?;
        let api_key = plan.api_key.clone();
        let (tx, rx) = mpsc::channel::<StreamEvent>(64);
        let parser = make_parser(&request);
        tokio::spawn(async move {
            pump_stream(response, parser, tx, provider, api_key).await;
        });
        Ok(rx)
    }

    fn name(&self) -> &str {
        "porcupine-ai"
    }

    fn supports_model(&self, _model: &Model) -> bool {
        true
    }
}

/// Pump an HTTP response body through the SSE decoder into `tx`.
///
/// The loop always ends with exactly one terminal event (`Done` or `Error`)
/// unless the receiver was dropped.
async fn pump_stream(
    response: reqwest::Response,
    mut parser: Box<dyn StreamParser>,
    tx: mpsc::Sender<StreamEvent>,
    provider: String,
    api_key: String,
) {
    use crate::sse::SseEvent;
    use futures_util::StreamExt;

    let mut decoder = SseDecoder::new();
    let mut byte_stream = response.bytes_stream();
    let mut utf8_tail: Vec<u8> = Vec::new();
    let mut terminated = false;

    'outer: while let Some(chunk) = byte_stream.next().await {
        let bytes = match chunk {
            Ok(bytes) => bytes,
            Err(e) => {
                let err = transport_error(&provider, &e, Some(&api_key));
                let message = normalize_error_message(0, &err.to_string(), Some(&api_key));
                let _ = tx
                    .send(StreamEvent::Error {
                        message,
                        retryable: true,
                    })
                    .await;
                return;
            }
        };
        utf8_tail.extend_from_slice(&bytes);
        // Feed complete UTF-8 prefixes; if an invalid UTF-8 byte sequence arrives
        // (`error_len().is_some()`), replace it with U+FFFD and advance so the stream
        // never stalls permanently.
        let mut text = String::new();
        loop {
            match std::str::from_utf8(&utf8_tail) {
                Ok(valid) => {
                    text.push_str(valid);
                    utf8_tail.clear();
                    break;
                }
                Err(e) => {
                    let valid_len = e.valid_up_to();
                    if valid_len > 0 {
                        if let Ok(valid) = std::str::from_utf8(&utf8_tail[..valid_len]) {
                            text.push_str(valid);
                        }
                        utf8_tail.drain(..valid_len);
                    }
                    if let Some(bad_len) = e.error_len() {
                        text.push('\u{FFFD}');
                        let drain_n = bad_len.min(utf8_tail.len());
                        utf8_tail.drain(..drain_n);
                    } else {
                        // Incomplete trailing multi-byte sequence: wait for next chunk.
                        break;
                    }
                }
            }
        }
        if text.is_empty() {
            continue;
        }

        for ev in decoder.push(&text) {
            for out in parser.parse(&ev) {
                let terminal = out.is_terminal();
                if tx.send(out).await.is_err() {
                    return;
                }
                if terminal {
                    terminated = true;
                    break 'outer;
                }
            }
        }
    }

    if !terminated {
        // Flush anything left in the decoder, then let the parser finalize.
        let mut events: Vec<SseEvent> = decoder.finish();
        let mut parsed: Vec<StreamEvent> = Vec::new();
        for ev in events.drain(..) {
            parsed.extend(parser.parse(&ev));
        }
        parsed.extend(parser.finish());
        let saw_terminal = parsed.iter().any(|e| e.is_terminal());
        for out in parsed {
            if tx.send(out).await.is_err() {
                return;
            }
        }
        if !saw_terminal {
            let _ = tx
                .send(StreamEvent::Error {
                    message: format!("{provider} stream ended without a terminal event"),
                    retryable: true,
                })
                .await;
        }
    } else {
        // Honour the contract: the stream ends right after the terminal event.
        // Any unfinished blocks are reported as an error so callers never see
        // a truncated success.
        let tail = parser.finish();
        let pending: Vec<StreamEvent> = tail.into_iter().filter(|e| !e.is_terminal()).collect();
        if !pending.is_empty() {
            let message = format!(
                "{provider} stream terminated with {} unfinished block(s)",
                pending.len()
            );
            let _ = tx
                .send(StreamEvent::Error {
                    message,
                    retryable: true,
                })
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use porcupine_core::{Message, ProviderId, ThinkingLevel};

    fn model(provider: &str, api: &str, base_url: &str) -> Model {
        Model {
            id: "test-model".into(),
            name: "Test Model".into(),
            provider: ProviderId::new(provider),
            api: WireApi::from_wire_name(api).unwrap(),
            base_url: base_url.into(),
            reasoning: true,
            input: vec!["text".into()],
            cost: Default::default(),
            context_window: 128_000,
            max_tokens: Some(8192),
            thinking_level_map: serde_json::json!({}),
            compat: serde_json::json!({}),
        }
    }

    fn request(model: Model) -> CompletionRequest {
        CompletionRequest {
            model,
            system: Some("sys".into()),
            messages: vec![Message::user("hi")],
            tools: vec![],
            max_tokens: Some(1024),
            temperature: None,
            thinking_level: ThinkingLevel::Off,
            session_id: None,
            cache_breakpoints: true,
        }
    }

    #[test]
    fn config_defaults_match_contract() {
        let cfg = ProviderConfig::default();
        assert_eq!(cfg.timeout_secs, 120);
        assert_eq!(cfg.max_retries, 3);
        assert!(cfg.api_key.is_none());
        assert!(cfg.runtime_session_id.is_none());
    }

    #[test]
    fn provider_generates_session_id_when_missing() {
        let p = AiProvider::new(ProviderConfig::default());
        assert!(!p.session_id().is_empty());
        // UUID v4 shape
        assert_eq!(p.session_id().len(), 36);
        assert!(p.session_id().contains('-'));
    }

    #[test]
    fn provider_keeps_configured_session_id() {
        let p = AiProvider::new(ProviderConfig::default().with_session_id("stable-session"));
        assert_eq!(p.session_id(), "stable-session");
    }

    #[test]
    fn provider_ignores_blank_session_id() {
        let cfg = ProviderConfig {
            runtime_session_id: Some("   ".into()),
            ..ProviderConfig::default()
        };
        let p = AiProvider::new(cfg);
        assert_ne!(p.session_id(), "   ");
        assert!(!p.session_id().is_empty());
    }

    #[test]
    fn explicit_api_key_wins_over_env() {
        let cfg = ProviderConfig::default().with_api_key("explicit-key");
        assert_eq!(resolve_api_key(&cfg, "anthropic").unwrap(), "explicit-key");
    }

    #[test]
    fn env_fallback_reads_provider_var() {
        // Use a unique provider name mapping we control by pointing at the
        // anthropic var through a temporarily-set env var guarded by a mutex.
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("ANTHROPIC_API_KEY", "env-anthropic-key");
        let cfg = ProviderConfig::default();
        assert_eq!(
            resolve_api_key(&cfg, "anthropic").unwrap(),
            "env-anthropic-key"
        );
        std::env::remove_var("ANTHROPIC_API_KEY");
    }

    #[test]
    fn missing_key_is_auth_error_without_secret() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("ANTHROPIC_API_KEY");
        let cfg = ProviderConfig::default();
        let err = resolve_api_key(&cfg, "anthropic").unwrap_err();
        match &err {
            PorcupineError::Auth(msg) => {
                assert!(msg.contains("ANTHROPIC_API_KEY"), "{msg}");
                assert!(!msg.contains("sk-"), "{msg}");
            }
            other => panic!("expected auth error, got {other:?}"),
        }
    }

    #[test]
    fn google_accepts_gemini_or_google_env() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("GEMINI_API_KEY");
        std::env::set_var("GOOGLE_API_KEY", "google-env-key");
        let cfg = ProviderConfig::default();
        assert_eq!(resolve_api_key(&cfg, "google").unwrap(), "google-env-key");
        std::env::set_var("GEMINI_API_KEY", "gemini-env-key");
        assert_eq!(resolve_api_key(&cfg, "google").unwrap(), "gemini-env-key");
        std::env::remove_var("GEMINI_API_KEY");
        std::env::remove_var("GOOGLE_API_KEY");
    }

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn endpoint_urls_are_assembled_per_protocol() {
        assert_eq!(
            endpoint_url(
                "https://api.anthropic.com",
                &model("anthropic", "anthropic-messages", "")
            ),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            endpoint_url(
                "https://api.anthropic.com/v1",
                &model("anthropic", "anthropic-messages", "")
            ),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            endpoint_url(
                "https://opencode.ai/zen/go",
                &model("opencode-go", "anthropic-messages", "")
            ),
            "https://opencode.ai/zen/go/v1/messages"
        );
        assert_eq!(
            endpoint_url(
                "https://opencode.ai/zen/go/v1",
                &model("opencode-go", "openai-completions", "")
            ),
            "https://opencode.ai/zen/go/v1/chat/completions"
        );
        assert_eq!(
            endpoint_url(
                "https://opencode.ai/zen/go/v1",
                &model("opencode-go", "openai-responses", "")
            ),
            "https://opencode.ai/zen/go/v1/responses"
        );
        assert_eq!(
            endpoint_url(
                "https://generativelanguage.googleapis.com/v1beta",
                &model("google", "google-genai", "")
            ),
            "https://generativelanguage.googleapis.com/v1beta/models/test-model:streamGenerateContent?alt=sse&key="
        );
    }

    #[test]
    fn base_url_precedence_override_then_model_then_catalog() {
        let m = model("anthropic", "anthropic-messages", "https://model.example");
        let cfg = ProviderConfig {
            base_url_override: Some("https://override.example/".into()),
            ..ProviderConfig::default()
        };
        let urls = resolve_base_urls(&cfg, &m);
        assert_eq!(urls[0], "https://override.example");
        assert_eq!(urls[1], "https://model.example");

        let cfg = ProviderConfig::default();
        let urls = resolve_base_urls(&cfg, &m);
        assert_eq!(urls[0], "https://model.example");

        // Empty model base_url falls through to the catalog lookup.
        let m2 = model("anthropic", "anthropic-messages", "");
        let urls = resolve_base_urls(&cfg, &m2);
        assert_eq!(urls[0], "https://api.anthropic.com");
    }

    #[test]
    fn plan_attaches_opencode_attribution() {
        let provider = AiProvider::new(ProviderConfig::default().with_api_key("k"));
        let m = model(
            "opencode-go",
            "openai-completions",
            "https://opencode.ai/zen/go/v1",
        );
        let plan = provider.plan_request(&request(m)).unwrap();
        assert_eq!(
            plan.header("x-opencode-session"),
            Some(provider.session_id())
        );
        assert_eq!(plan.header("x-opencode-client"), Some("porcupine"));
        assert_eq!(plan.header("authorization"), Some("Bearer k"));
        assert_eq!(plan.url, "https://opencode.ai/zen/go/v1/chat/completions");
    }

    #[test]
    fn plan_request_session_overrides_runtime_session() {
        let provider = AiProvider::new(ProviderConfig::default().with_api_key("k"));
        let m = model(
            "opencode-go",
            "openai-completions",
            "https://opencode.ai/zen/go/v1",
        );
        let mut req = request(m);
        req.session_id = Some("live-session".into());
        let plan = provider.plan_request(&req).unwrap();
        assert_eq!(plan.header("x-opencode-session"), Some("live-session"));
    }

    #[test]
    fn plan_no_attribution_for_anthropic() {
        let provider = AiProvider::new(ProviderConfig::default().with_api_key("k"));
        let m = model(
            "anthropic",
            "anthropic-messages",
            "https://api.anthropic.com",
        );
        let plan = provider.plan_request(&request(m)).unwrap();
        assert!(plan.header("x-opencode-session").is_none());
        assert_eq!(plan.header("x-api-key"), Some("k"));
        assert_eq!(plan.header("anthropic-version"), Some("2023-06-01"));
    }

    #[test]
    fn plan_anthropic_on_opencode_host_gets_attribution() {
        let provider = AiProvider::new(ProviderConfig::default().with_api_key("k"));
        let m = model(
            "opencode-go",
            "anthropic-messages",
            "https://opencode.ai/zen/go",
        );
        let plan = provider.plan_request(&request(m)).unwrap();
        assert_eq!(
            plan.header("x-opencode-session"),
            Some(provider.session_id())
        );
        assert_eq!(plan.header("x-opencode-client"), Some("porcupine"));
    }

    #[test]
    fn plan_body_matches_protocol() {
        let provider = AiProvider::new(ProviderConfig::default().with_api_key("k"));
        let m = model("openai", "openai-responses", "https://api.openai.com/v1");
        let plan = provider.plan_request(&request(m)).unwrap();
        assert!(plan.body.get("input").is_some());
        assert_eq!(plan.body["stream"], true);
    }

    #[test]
    fn provider_default_base_urls() {
        assert_eq!(
            provider_default_base_url("anthropic", WireApi::AnthropicMessages),
            "https://api.anthropic.com"
        );
        assert_eq!(
            provider_default_base_url("opencode-go", WireApi::OpenAiCompletions),
            "https://opencode.ai/zen"
        );
        assert_eq!(
            provider_default_base_url("mystery", WireApi::GoogleGenAi),
            "https://generativelanguage.googleapis.com/v1beta"
        );
    }

    #[test]
    fn retry_after_parses_seconds_and_dates() {
        assert_eq!(parse_retry_after_ms("1"), Some(1000));
        assert_eq!(parse_retry_after_ms(" 2 "), Some(2000));
        assert_eq!(parse_retry_after_ms("0"), Some(0));
        assert_eq!(parse_retry_after_ms("1.5"), Some(1500));
        assert_eq!(parse_retry_after_ms(""), None);
        assert_eq!(parse_retry_after_ms("soon"), None);
        // A date in the past clamps to zero rather than going negative.
        assert_eq!(
            parse_retry_after_ms("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(0)
        );
    }

    #[test]
    fn default_user_agent_is_set() {
        assert_eq!(
            AiProvider::new(ProviderConfig::default())
                .config()
                .user_agent,
            None
        );
        assert_eq!(DEFAULT_USER_AGENT, "porcupine-rs/0.1");
    }
}
