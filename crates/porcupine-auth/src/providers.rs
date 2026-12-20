//! Per-provider OAuth configurations and API-key metadata.
//!
//! The endpoint URLs, client ids, scopes and flow kinds mirror the TypeScript
//! build (`packages/ai/src/auth/oauth/*.ts`). Client ids are public OAuth
//! client identifiers (they are embedded in the authorize URL the user's
//! browser visits) and are still redacted in `Debug` output for consistency
//! with the rest of the crate.
//!
//! Nothing here performs I/O: this is a pure data catalog that
//! [`crate::login_flow`] and the CLI drive.

use crate::redact::redact_secret;
use crate::store::normalize_provider;
use std::fmt;

/// Which OAuth grant a provider uses.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuthFlowKind {
    /// Authorization code + PKCE (S256) with a loopback callback listener.
    Pkce,
    /// RFC 8628 device authorization grant (user code + polling).
    DeviceCode,
}

impl OAuthFlowKind {
    /// Stable machine-readable name.
    pub fn as_str(&self) -> &'static str {
        match self {
            OAuthFlowKind::Pkce => "pkce",
            OAuthFlowKind::DeviceCode => "device_code",
        }
    }

    /// Human-readable label for pickers.
    pub fn display_name(&self) -> &'static str {
        match self {
            OAuthFlowKind::Pkce => "browser sign-in (PKCE)",
            OAuthFlowKind::DeviceCode => "device code",
        }
    }
}

impl fmt::Display for OAuthFlowKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a provider's token endpoint expects the request body of an
/// authorization-code exchange (and refresh).
///
/// Standard OAuth 2.0 (RFC 6749 §4.1.3) uses `application/x-www-form-urlencoded`;
/// Anthropic's Claude Pro/Max endpoint (`/v1/oauth/token`) expects a JSON object
/// (`packages/ai/src/auth/oauth/anthropic.ts` posts `JSON.stringify({...})`
/// with `Content-Type: application/json`).
#[derive(
    Clone, Copy, PartialEq, Eq, Debug, Hash, Default, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TokenBodyFormat {
    /// `application/x-www-form-urlencoded` (the OAuth 2.0 default).
    #[default]
    FormUrlEncoded,
    /// `application/json` — the body is a JSON object of the same fields.
    Json,
}

impl TokenBodyFormat {
    /// Stable machine-readable name.
    pub fn as_str(&self) -> &'static str {
        match self {
            TokenBodyFormat::FormUrlEncoded => "form_urlencoded",
            TokenBodyFormat::Json => "json",
        }
    }

    /// `true` when the token body is a JSON object.
    pub fn is_json(&self) -> bool {
        matches!(self, TokenBodyFormat::Json)
    }
}

impl fmt::Display for TokenBodyFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Static OAuth configuration for one provider.
#[derive(Clone, PartialEq, Eq)]
pub struct OAuthProviderConfig {
    /// Canonical provider id (`anthropic`, `openai-codex`, …).
    pub provider: String,
    /// Display name shown in provider pickers.
    pub display_name: String,
    /// Selector label for the "sign in" option, when the provider has one.
    pub login_label: Option<String>,
    /// Which grant this provider uses.
    pub flow: OAuthFlowKind,
    /// Authorization endpoint (PKCE flows).
    pub authorize_url: String,
    /// Token endpoint (exchanges the code / refreshes).
    pub token_url: String,
    /// Dedicated token endpoint for the `refresh_token` grant.
    ///
    /// `None` means "reuse [`Self::token_url`]" — see
    /// [`OAuthProviderConfig::refresh_endpoint`].
    pub refresh_url: Option<String>,
    /// Public OAuth client id.
    pub client_id: String,
    /// Space-separated scopes requested at authorize/device time.
    pub scopes: Vec<String>,
    /// Extra query parameters appended to the authorize URL verbatim.
    pub extra_authorize_params: Vec<(String, String)>,
    /// Extra `Accept`/`Content-Type`/provider headers sent on token requests.
    pub extra_headers: Vec<(String, String)>,
    /// Loopback callback path (PKCE flows). `None` = let the flow pick an
    /// ephemeral port and the provider's default path.
    pub callback_path: Option<String>,
    /// Loopback callback port (PKCE flows) when the provider requires a
    /// registered port. `None` = ephemeral free port.
    pub callback_port: Option<u16>,
    /// Device-authorization endpoint (device-code flows).
    pub device_authorization_url: Option<String>,
    /// A user-facing URL shown for device flows (follows the provider's spec).
    pub device_verification_url: Option<String>,
    /// `response_type` sent to the authorize endpoint for device flows that
    /// still use a browser hand-off.
    pub device_oauth_scope: Option<String>,
    /// Wire encoding of the token-endpoint request body.
    pub token_body_format: TokenBodyFormat,
}

impl fmt::Debug for OAuthProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthProviderConfig")
            .field("provider", &self.provider)
            .field("display_name", &self.display_name)
            .field("login_label", &self.login_label)
            .field("flow", &self.flow)
            .field("authorize_url", &self.authorize_url)
            .field("token_url", &self.token_url)
            .field("refresh_url", &self.refresh_url)
            .field("client_id", &redact_secret(&self.client_id))
            .field("scopes", &self.scopes)
            .field("extra_authorize_params", &self.extra_authorize_params)
            .field("extra_headers", &self.extra_headers)
            .field("callback_path", &self.callback_path)
            .field("callback_port", &self.callback_port)
            .field("device_authorization_url", &self.device_authorization_url)
            .field("device_verification_url", &self.device_verification_url)
            .field("token_body_format", &self.token_body_format)
            .finish()
    }
}

impl OAuthProviderConfig {
    /// Scope string sent on the wire (space separated).
    pub fn scope_string(&self) -> String {
        self.scopes.join(" ")
    }

    /// Device-authorization endpoint, if this provider uses a device flow.
    pub fn device_endpoint(&self) -> Option<&str> {
        self.device_authorization_url.as_deref()
    }

    /// Endpoint used for the `refresh_token` grant.
    ///
    /// Falls back to [`Self::token_url`] when no dedicated refresh URL is
    /// configured — which is what every OAuth 2.0 provider in the catalog does.
    pub fn refresh_endpoint(&self) -> &str {
        match self.refresh_url.as_deref() {
            Some(url) if !url.trim().is_empty() => url,
            _ => &self.token_url,
        }
    }

    /// True when a dedicated refresh endpoint differs from the token endpoint.
    pub fn has_distinct_refresh_endpoint(&self) -> bool {
        self.refresh_endpoint() != self.token_url
    }

    /// True when every endpoint this provider needs is non-empty.
    pub fn is_well_formed(&self) -> bool {
        if self.provider.trim().is_empty()
            || self.client_id.trim().is_empty()
            || self.token_url.trim().is_empty()
        {
            return false;
        }
        match self.flow {
            OAuthFlowKind::Pkce => !self.authorize_url.trim().is_empty(),
            OAuthFlowKind::DeviceCode => self
                .device_authorization_url
                .as_deref()
                .is_some_and(|u| !u.trim().is_empty()),
        }
    }

    /// A copy of this config with its endpoints rewritten to a different
    /// origin — used by tests to point a real provider config at a local mock
    /// server without touching the catalog.
    ///
    /// `rewrite` receives the original URL and returns the replacement.
    pub fn with_endpoint_rewrite<F>(&self, mut rewrite: F) -> Self
    where
        F: FnMut(&str) -> String,
    {
        let mut out = self.clone();
        if !out.authorize_url.is_empty() {
            out.authorize_url = rewrite(&out.authorize_url);
        }
        if !out.token_url.is_empty() {
            out.token_url = rewrite(&out.token_url);
        }
        if let Some(url) = &out.refresh_url {
            out.refresh_url = Some(rewrite(url));
        }
        if let Some(url) = &out.device_authorization_url {
            out.device_authorization_url = Some(rewrite(url));
        }
        if let Some(url) = &out.device_verification_url {
            out.device_verification_url = Some(rewrite(url));
        }
        out
    }
}

/// Anthropic's public OAuth client id (Claude Pro/Max sign-in).
pub const ANTHROPIC_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
/// OpenAI Codex's public OAuth client id (ChatGPT Plus/Pro sign-in).
pub const OPENAI_CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// GitHub Copilot's public OAuth client id (device flow).
pub const GITHUB_COPILOT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
/// Google's public OAuth client id (installed-app / loopback flow).
pub const GOOGLE_CLIENT_ID: &str =
    "681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j.apps.googleusercontent.com";

/// Default loopback path used by the PKCE providers that allow a free port.
pub const DEFAULT_CALLBACK_PATH: &str = "/callback";

/// Build the four core OAuth provider configurations.
pub fn all_oauth_providers() -> Vec<OAuthProviderConfig> {
    vec![
        anthropic_oauth(),
        openai_codex_oauth(),
        github_copilot_oauth(),
        google_oauth(),
    ]
}

/// Anthropic (Claude Pro/Max) — PKCE authorization code against
/// `claude.ai/oauth/authorize`, token exchange at `platform.claude.com`.
pub fn anthropic_oauth() -> OAuthProviderConfig {
    OAuthProviderConfig {
        provider: "anthropic".to_string(),
        display_name: "Anthropic (Claude Pro/Max)".to_string(),
        login_label: Some("Sign in with Claude Pro/Max".to_string()),
        flow: OAuthFlowKind::Pkce,
        authorize_url: "https://claude.ai/oauth/authorize".to_string(),
        token_url: "https://platform.claude.com/v1/oauth/token".to_string(),
        // Anthropic refreshes against the same `/v1/oauth/token` endpoint.
        refresh_url: None,
        client_id: ANTHROPIC_CLIENT_ID.to_string(),
        scopes: vec![
            "org:create_api_key".to_string(),
            "user:profile".to_string(),
            "user:inference".to_string(),
            "user:sessions:claude_code".to_string(),
            "user:mcp_servers".to_string(),
            "user:file_upload".to_string(),
        ],
        // `code=true` is what the TS client sends; the flow code adds the
        // standard PKCE/state parameters.
        extra_authorize_params: vec![("code".to_string(), "true".to_string())],
        // `packages/ai/src/auth/oauth/anthropic.ts` posts a JSON object with
        // `Content-Type: application/json` to `/v1/oauth/token`.
        extra_headers: Vec::new(),
        token_body_format: TokenBodyFormat::Json,
        callback_path: Some("/callback".to_string()),
        callback_port: Some(53692),
        device_authorization_url: None,
        device_verification_url: None,
        device_oauth_scope: None,
    }
}

/// OpenAI Codex (ChatGPT Plus/Pro) — PKCE authorization code with extra
/// Codex-specific authorize parameters.
pub fn openai_codex_oauth() -> OAuthProviderConfig {
    OAuthProviderConfig {
        provider: "openai-codex".to_string(),
        display_name: "OpenAI (ChatGPT Plus/Pro)".to_string(),
        login_label: Some("Sign in with ChatGPT".to_string()),
        flow: OAuthFlowKind::Pkce,
        authorize_url: "https://auth.openai.com/oauth/authorize".to_string(),
        token_url: "https://auth.openai.com/oauth/token".to_string(),
        refresh_url: None,
        client_id: OPENAI_CODEX_CLIENT_ID.to_string(),
        scopes: vec![
            "openid".to_string(),
            "profile".to_string(),
            "email".to_string(),
            "offline_access".to_string(),
        ],
        extra_authorize_params: vec![
            ("id_token_add_organizations".to_string(), "true".to_string()),
            ("codex_cli_simplified_flow".to_string(), "true".to_string()),
            ("originator".to_string(), "porcupine".to_string()),
        ],
        extra_headers: Vec::new(),
        callback_path: Some("/auth/callback".to_string()),
        callback_port: Some(1455),
        device_authorization_url: Some(
            "https://auth.openai.com/api/accounts/deviceauth/usercode".to_string(),
        ),
        device_verification_url: Some("https://auth.openai.com/codex/device".to_string()),
        device_oauth_scope: None,
        // Codex exchanges the PKCE code with `URLSearchParams`
        // (`application/x-www-form-urlencoded`).
        token_body_format: TokenBodyFormat::FormUrlEncoded,
    }
}

/// GitHub Copilot — RFC 8628 device flow against GitHub, then a Copilot
/// token exchange using the resulting GitHub access token.
pub fn github_copilot_oauth() -> OAuthProviderConfig {
    OAuthProviderConfig {
        provider: "github-copilot".to_string(),
        display_name: "GitHub Copilot".to_string(),
        login_label: Some("Sign in with GitHub".to_string()),
        flow: OAuthFlowKind::DeviceCode,
        authorize_url: String::new(),
        token_url: "https://github.com/login/oauth/access_token".to_string(),
        refresh_url: None,
        client_id: GITHUB_COPILOT_CLIENT_ID.to_string(),
        scopes: vec!["read:user".to_string()],
        extra_authorize_params: Vec::new(),
        extra_headers: vec![(
            "User-Agent".to_string(),
            "GitHubCopilotChat/0.35.0".to_string(),
        )],
        callback_path: None,
        callback_port: None,
        device_authorization_url: Some("https://github.com/login/device/code".to_string()),
        device_verification_url: Some("https://github.com/login/device".to_string()),
        device_oauth_scope: None,
        token_body_format: TokenBodyFormat::FormUrlEncoded,
    }
}

/// Google / Gemini — PKCE authorization code against Google's OAuth endpoints.
pub fn google_oauth() -> OAuthProviderConfig {
    OAuthProviderConfig {
        provider: "google".to_string(),
        display_name: "Google (Gemini)".to_string(),
        login_label: Some("Sign in with Google".to_string()),
        flow: OAuthFlowKind::Pkce,
        authorize_url: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
        token_url: "https://oauth2.googleapis.com/token".to_string(),
        refresh_url: None,
        client_id: GOOGLE_CLIENT_ID.to_string(),
        scopes: vec![
            "https://www.googleapis.com/auth/generative-language".to_string(),
            "https://www.googleapis.com/auth/cloud-platform".to_string(),
        ],
        // Google requires this on the authorize URL for loopback redirects.
        extra_authorize_params: vec![("access_type".to_string(), "offline".to_string())],
        extra_headers: Vec::new(),
        callback_path: Some(DEFAULT_CALLBACK_PATH.to_string()),
        callback_port: None,
        device_authorization_url: Some("https://oauth2.googleapis.com/device/code".to_string()),
        device_verification_url: Some("https://www.google.com/device".to_string()),
        device_oauth_scope: None,
        token_body_format: TokenBodyFormat::FormUrlEncoded,
    }
}

/// Every provider id that supports an OAuth login flow.
pub fn oauth_provider_ids() -> Vec<String> {
    all_oauth_providers()
        .into_iter()
        .map(|p| p.provider)
        .collect()
}

/// Look up an OAuth configuration by provider id (normalized, lowercase).
///
/// Accepts a few documented aliases (e.g. `gemini` -> `google`,
/// `openai` -> `openai-codex`) so `/login gemini` works.
pub fn oauth_provider(provider: &str) -> Option<OAuthProviderConfig> {
    let key = normalize_provider(provider);
    let key = match key.as_str() {
        "gemini" | "google-gemini" | "google-ai" | "google-genai" => "google",
        "claude" | "claude-code" | "anthropic-oauth" => "anthropic",
        "openai" | "codex" | "chatgpt" => "openai-codex",
        "copilot" | "github-copilot-oauth" | "githubcopilot" => "github-copilot",
        other => other,
    };
    all_oauth_providers()
        .into_iter()
        .find(|cfg| cfg.provider == key)
}

/// True when `provider` has an OAuth login flow in this build.
pub fn supports_oauth(provider: &str) -> bool {
    oauth_provider(provider).is_some()
}

/// The OAuth flow kind for `provider`, when it supports OAuth.
pub fn oauth_flow_kind(provider: &str) -> Option<OAuthFlowKind> {
    oauth_provider(provider).map(|cfg| cfg.flow)
}

/// Primary environment variable that can supply an API key for a provider.
///
/// Mirrors the TS `envMap` for the providers the Rust build knows about. This
/// is the API-key half of the login picker; OAuth providers appear in both
/// catalogs when they also accept a key.
pub fn api_key_env(provider: &str) -> Option<&'static str> {
    api_key_env_vars(provider).first().copied()
}

/// Every environment variable checked for a provider, primary first.
pub fn api_key_env_vars(provider: &str) -> &'static [&'static str] {
    match normalize_provider(provider).as_str() {
        "anthropic" | "claude" | "claude-code" => &[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_OAUTH_TOKEN",
        ],
        "openai" | "codex" => &["OPENAI_API_KEY"],
        "openai-codex" | "chatgpt" => &["OPENAI_API_KEY"],
        "google" | "gemini" | "google-genai" | "google-ai" => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        "google-vertex" => &["GOOGLE_CLOUD_API_KEY"],
        "github-copilot" | "copilot" => &["COPILOT_GITHUB_TOKEN", "GITHUB_TOKEN"],
        "opencode" | "opencode-go" | "opencode-go-sub" | "opencode-zen" => &["OPENCODE_API_KEY"],
        "xai" | "grok" => &["XAI_API_KEY"],
        "openrouter" => &["OPENROUTER_API_KEY"],
        "deepseek" => &["DEEPSEEK_API_KEY"],
        "groq" => &["GROQ_API_KEY"],
        "mistral" => &["MISTRAL_API_KEY"],
        "cerebras" => &["CEREBRAS_API_KEY"],
        "together" | "togetherai" | "together-ai" => &["TOGETHER_API_KEY"],
        "fireworks" => &["FIREWORKS_API_KEY"],
        "huggingface" => &["HF_TOKEN"],
        "moonshotai" | "moonshotai-cn" => &["MOONSHOT_API_KEY"],
        "minimax" => &["MINIMAX_API_KEY"],
        "minimax-cn" => &["MINIMAX_CN_API_KEY"],
        "zai" => &["ZAI_API_KEY"],
        "zai-coding-cn" => &["ZAI_CODING_CN_API_KEY"],
        "nvidia" => &["NVIDIA_API_KEY"],
        "cline" => &["CLINE_API_KEY"],
        "azure-openai-responses" => &["AZURE_OPENAI_API_KEY"],
        "vercel-ai-gateway" => &["AI_GATEWAY_API_KEY"],
        "cloudflare-workers-ai" | "cloudflare-ai-gateway" => &["CLOUDFLARE_API_KEY"],
        "kimi-coding" | "kimi" => &["KIMI_API_KEY"],
        "xiaomi" => &["XIAOMI_API_KEY"],
        "qwen-token-plan" => &["QWEN_TOKEN_PLAN_API_KEY"],
        "qwen-token-plan-cn" => &["QWEN_TOKEN_PLAN_CN_API_KEY"],
        "ant-ling" => &["ANT_LING_API_KEY"],
        "radius" => &["RADIUS_API_KEY"],
        _ => &[],
    }
}

/// Display name for a provider in login/picker UI.
pub fn provider_display_name(provider: &str) -> String {
    if let Some(cfg) = oauth_provider(provider) {
        return cfg.display_name;
    }
    let key = normalize_provider(provider);
    match key.as_str() {
        "openai" | "codex" => "OpenAI".to_string(),
        "gemini" => "Google (Gemini)".to_string(),
        "opencode" | "opencode-go" => "OpenCode".to_string(),
        "xai" => "xAI".to_string(),
        "" => "Unknown provider".to_string(),
        other => {
            // Title-case hyphenated ids: `deepseek` -> `Deepseek`,
            // `xai` -> `Xai`, `zai-coding-cn` -> `Zai Coding Cn`.
            other
                .split('-')
                .map(|part| {
                    let mut chars = part.chars();
                    match chars.next() {
                        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                        None => String::new(),
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        }
    }
}

/// One row of the `/login` provider picker: either an OAuth sign-in or an API
/// key entry (some providers offer both).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ProviderPickerEntry {
    /// Canonical provider id.
    pub provider: String,
    /// Display name for the row.
    pub display_name: String,
    /// `oauth` or `api_key`.
    pub auth_type: PickerAuthType,
}

/// Which kind of credential a picker row collects.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PickerAuthType {
    OAuth,
    ApiKey,
}

impl PickerAuthType {
    /// Stable machine-readable name.
    pub fn as_str(&self) -> &'static str {
        match self {
            PickerAuthType::OAuth => "oauth",
            PickerAuthType::ApiKey => "api_key",
        }
    }

    /// Human-readable label matching the TS selector ("subscription" vs
    /// "API key").
    pub fn display_name(&self) -> &'static str {
        match self {
            PickerAuthType::OAuth => "subscription",
            PickerAuthType::ApiKey => "API key",
        }
    }
}

impl fmt::Display for PickerAuthType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Build picker rows for the given catalog providers.
///
/// A provider that supports OAuth contributes an OAuth row; every provider
/// with a known API-key env var contributes an API-key row. Rows are ordered
/// OAuth-first per provider, then API key, so the picker shows the
/// subscription option above the plain key option.
pub fn picker_entries(catalog_providers: &[String]) -> Vec<ProviderPickerEntry> {
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for raw in catalog_providers {
        let provider = normalize_provider(raw);
        if provider.is_empty() || seen.contains(&provider) {
            continue;
        }
        seen.push(provider.clone());
        if let Some(cfg) = oauth_provider(&provider) {
            out.push(ProviderPickerEntry {
                provider: cfg.provider.clone(),
                display_name: cfg
                    .login_label
                    .clone()
                    .unwrap_or_else(|| cfg.display_name.clone()),
                auth_type: PickerAuthType::OAuth,
            });
        }
        if api_key_env(&provider).is_some() {
            out.push(ProviderPickerEntry {
                provider: provider.clone(),
                display_name: provider_display_name(&provider),
                auth_type: PickerAuthType::ApiKey,
            });
        }
    }
    out
}

/// Every provider id the crate knows how to store a credential for, sorted.
pub fn all_known_providers() -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for cfg in all_oauth_providers() {
        ids.push(cfg.provider);
    }
    for id in API_KEY_PROVIDERS {
        ids.push((*id).to_string());
    }
    ids.sort();
    ids.dedup();
    ids
}

/// Provider ids that have a documented API-key environment variable.
const API_KEY_PROVIDERS: &[&str] = &[
    "anthropic",
    "openai",
    "google",
    "google-vertex",
    "github-copilot",
    "opencode",
    "opencode-go",
    "xai",
    "openrouter",
    "deepseek",
    "groq",
    "mistral",
    "cerebras",
    "together",
    "fireworks",
    "huggingface",
    "moonshotai",
    "minimax",
    "minimax-cn",
    "zai",
    "zai-coding-cn",
    "nvidia",
    "cline",
    "azure-openai-responses",
    "vercel-ai-gateway",
    "cloudflare-workers-ai",
    "cloudflare-ai-gateway",
    "kimi-coding",
    "xiaomi",
    "qwen-token-plan",
    "qwen-token-plan-cn",
    "ant-ling",
    "radius",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_oauth_providers_has_the_four_core_providers() {
        let providers = all_oauth_providers();
        assert_eq!(providers.len(), 4, "{:?}", oauth_provider_ids());
        for expected in ["anthropic", "openai-codex", "github-copilot", "google"] {
            assert!(
                providers.iter().any(|p| p.provider == expected),
                "missing OAuth provider {expected}"
            );
            assert!(supports_oauth(expected));
        }
        assert!(!supports_oauth("definitely-not-a-provider"));
    }

    #[test]
    fn every_provider_has_non_empty_endpoints_and_client_id() {
        for cfg in all_oauth_providers() {
            assert!(cfg.is_well_formed(), "malformed config: {cfg:?}");
            assert!(!cfg.client_id.trim().is_empty(), "{}", cfg.provider);
            assert!(!cfg.token_url.trim().is_empty(), "{}", cfg.provider);
            assert!(
                cfg.token_url.starts_with("https://"),
                "token url must be https for {}",
                cfg.provider
            );
            assert!(!cfg.scopes.is_empty(), "{} has no scopes", cfg.provider);
            match cfg.flow {
                OAuthFlowKind::Pkce => {
                    assert!(
                        cfg.authorize_url.starts_with("https://"),
                        "authorize url must be https for {}",
                        cfg.provider
                    );
                    assert!(cfg.callback_path.is_some(), "{}", cfg.provider);
                }
                OAuthFlowKind::DeviceCode => {
                    let device = cfg.device_endpoint().expect("device endpoint");
                    assert!(device.starts_with("https://"), "{}", cfg.provider);
                    assert!(cfg.device_verification_url.is_some(), "{}", cfg.provider);
                }
            }
        }
    }

    #[test]
    fn anthropic_endpoints_match_the_ts_reference() {
        let cfg = oauth_provider("anthropic").expect("anthropic");
        assert_eq!(cfg.flow, OAuthFlowKind::Pkce);
        assert_eq!(cfg.authorize_url, "https://claude.ai/oauth/authorize");
        assert_eq!(cfg.token_url, "https://platform.claude.com/v1/oauth/token");
        assert_eq!(cfg.client_id, "9d1c250a-e61b-44d9-88ed-5944d1962f5e");
        assert_eq!(cfg.callback_path.as_deref(), Some("/callback"));
        assert_eq!(cfg.callback_port, Some(53692));
        assert_eq!(
            cfg.scope_string(),
            "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload"
        );
        assert!(cfg
            .extra_authorize_params
            .iter()
            .any(|(k, v)| k == "code" && v == "true"));
        // `anthropic.ts` posts a JSON object to `/v1/oauth/token`.
        assert_eq!(cfg.token_body_format, TokenBodyFormat::Json);
        assert!(cfg.token_body_format.is_json());
        assert_eq!(cfg.token_body_format.as_str(), "json");
    }

    #[test]
    fn standard_oauth_providers_keep_form_encoded_token_bodies() {
        assert_eq!(
            openai_codex_oauth().token_body_format,
            TokenBodyFormat::FormUrlEncoded
        );
        assert_eq!(
            github_copilot_oauth().token_body_format,
            TokenBodyFormat::FormUrlEncoded
        );
        assert_eq!(
            google_oauth().token_body_format,
            TokenBodyFormat::FormUrlEncoded
        );
        // The default is form encoding (RFC 6749 §4.1.3).
        assert_eq!(TokenBodyFormat::default(), TokenBodyFormat::FormUrlEncoded);
        assert_eq!(
            TokenBodyFormat::FormUrlEncoded.to_string(),
            "form_urlencoded"
        );
        assert!(serde_json::to_string(&TokenBodyFormat::Json)
            .unwrap()
            .contains("json"));
    }

    #[test]
    fn openai_codex_endpoints_and_extra_params_match_the_ts_reference() {
        let cfg = oauth_provider("openai-codex").expect("openai-codex");
        assert_eq!(cfg.flow, OAuthFlowKind::Pkce);
        assert_eq!(cfg.authorize_url, "https://auth.openai.com/oauth/authorize");
        assert_eq!(cfg.token_url, "https://auth.openai.com/oauth/token");
        assert_eq!(cfg.client_id, "app_EMoamEEZ73f0CkXaXp7hrann");
        assert_eq!(cfg.callback_port, Some(1455));
        assert_eq!(cfg.callback_path.as_deref(), Some("/auth/callback"));
        assert_eq!(cfg.scope_string(), "openid profile email offline_access");
        for (key, value) in [
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("originator", "porcupine"),
        ] {
            assert!(
                cfg.extra_authorize_params
                    .iter()
                    .any(|(k, v)| k == key && v == value),
                "missing extra param {key}={value}"
            );
        }
        assert_eq!(
            cfg.device_endpoint(),
            Some("https://auth.openai.com/api/accounts/deviceauth/usercode")
        );
    }

    #[test]
    fn github_copilot_is_a_device_flow() {
        let cfg = oauth_provider("github-copilot").expect("github-copilot");
        assert_eq!(cfg.flow, OAuthFlowKind::DeviceCode);
        assert_eq!(cfg.client_id, "Iv1.b507a08c87ecfe98");
        assert_eq!(
            cfg.device_endpoint(),
            Some("https://github.com/login/device/code")
        );
        assert_eq!(cfg.token_url, "https://github.com/login/oauth/access_token");
        assert_eq!(cfg.scope_string(), "read:user");
        assert!(cfg
            .extra_headers
            .iter()
            .any(|(k, v)| k == "User-Agent" && v == "GitHubCopilotChat/0.35.0"));
    }

    #[test]
    fn google_is_a_pkce_flow_and_accepts_the_gemini_alias() {
        let cfg = oauth_provider("google").expect("google");
        assert_eq!(cfg.flow, OAuthFlowKind::Pkce);
        assert_eq!(
            cfg.authorize_url,
            "https://accounts.google.com/o/oauth2/v2/auth"
        );
        assert_eq!(cfg.token_url, "https://oauth2.googleapis.com/token");
        assert!(cfg.scope_string().contains("generative-language"));
        assert_eq!(oauth_flow_kind("gemini"), Some(OAuthFlowKind::Pkce));
        assert!(supports_oauth("gemini"));
        assert_eq!(oauth_provider("gemini").unwrap().provider, "google");
    }

    #[test]
    fn provider_lookup_normalizes_and_supports_aliases() {
        assert_eq!(oauth_provider("Anthropic").unwrap().provider, "anthropic");
        assert_eq!(oauth_provider("  CLAUDE ").unwrap().provider, "anthropic");
        assert_eq!(oauth_provider("openai").unwrap().provider, "openai-codex");
        assert_eq!(
            oauth_provider("COPILOT").unwrap().provider,
            "github-copilot"
        );
        assert!(oauth_provider("nope").is_none());
        assert!(oauth_provider("").is_none());
    }

    #[test]
    fn oauth_provider_ids_are_unique() {
        let ids = oauth_provider_ids();
        let mut sorted = ids.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(ids.len(), sorted.len());
    }

    #[test]
    fn api_key_env_covers_the_catalog_providers() {
        assert_eq!(api_key_env("anthropic"), Some("ANTHROPIC_API_KEY"));
        assert_eq!(api_key_env("openai"), Some("OPENAI_API_KEY"));
        assert_eq!(api_key_env("google"), Some("GEMINI_API_KEY"));
        assert_eq!(api_key_env("gemini"), Some("GEMINI_API_KEY"));
        assert_eq!(api_key_env("xai"), Some("XAI_API_KEY"));
        assert_eq!(api_key_env("openrouter"), Some("OPENROUTER_API_KEY"));
        assert_eq!(api_key_env("github-copilot"), Some("COPILOT_GITHUB_TOKEN"));
        assert_eq!(api_key_env("totally-unknown"), None);
        assert!(api_key_env_vars("anthropic").contains(&"ANTHROPIC_AUTH_TOKEN"));
        assert_eq!(
            api_key_env_vars("google"),
            &["GEMINI_API_KEY", "GOOGLE_API_KEY"]
        );
        assert!(api_key_env_vars("totally-unknown").is_empty());
    }

    #[test]
    fn display_names_are_human_readable() {
        assert_eq!(
            provider_display_name("anthropic"),
            "Anthropic (Claude Pro/Max)"
        );
        assert_eq!(provider_display_name("openai"), "OpenAI (ChatGPT Plus/Pro)");
        assert_eq!(provider_display_name("deepseek"), "Deepseek");
        assert_eq!(provider_display_name("zai-coding-cn"), "Zai Coding Cn");
        assert_eq!(provider_display_name(""), "Unknown provider");
    }

    #[test]
    fn picker_entries_list_oauth_before_api_key_and_dedup() {
        let catalog = vec![
            "anthropic".to_string(),
            "anthropic".to_string(),
            "openai".to_string(),
            "mistral".to_string(),
            "mystery".to_string(),
        ];
        let entries = picker_entries(&catalog);
        let pairs: Vec<(String, PickerAuthType)> = entries
            .iter()
            .map(|e| (e.provider.clone(), e.auth_type))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("anthropic".to_string(), PickerAuthType::OAuth),
                ("anthropic".to_string(), PickerAuthType::ApiKey),
                ("openai-codex".to_string(), PickerAuthType::OAuth),
                ("openai".to_string(), PickerAuthType::ApiKey),
                ("mistral".to_string(), PickerAuthType::ApiKey),
            ]
        );
        assert_eq!(PickerAuthType::OAuth.display_name(), "subscription");
        assert_eq!(PickerAuthType::ApiKey.display_name(), "API key");
    }

    #[test]
    fn picker_entries_handles_an_empty_catalog() {
        assert!(picker_entries(&[]).is_empty());
    }

    #[test]
    fn all_known_providers_includes_oauth_and_api_key_providers() {
        let known = all_known_providers();
        assert!(known.contains(&"anthropic".to_string()));
        assert!(known.contains(&"google".to_string()));
        assert!(known.contains(&"mistral".to_string()));
        let mut sorted = known.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(known, sorted, "sorted and deduped");
    }

    #[test]
    fn config_debug_redacts_the_client_id() {
        let cfg = anthropic_oauth();
        let debug = format!("{cfg:?}");
        assert!(
            !debug.contains("9d1c250a-e61b-44d9-88ed-5944d1962f5e"),
            "client id leaked: {debug}"
        );
        assert!(debug.contains("claude.ai"), "{debug}");
    }

    #[test]
    fn endpoint_rewrite_only_touches_endpoints() {
        let cfg = openai_codex_oauth().with_endpoint_rewrite(|url| {
            url.replace("https://auth.openai.com", "http://127.0.0.1:9999")
        });
        assert_eq!(cfg.authorize_url, "http://127.0.0.1:9999/oauth/authorize");
        assert_eq!(cfg.token_url, "http://127.0.0.1:9999/oauth/token");
        assert_eq!(cfg.client_id, OPENAI_CODEX_CLIENT_ID);
        assert_eq!(
            cfg.device_endpoint(),
            Some("http://127.0.0.1:9999/api/accounts/deviceauth/usercode")
        );
        assert_eq!(
            cfg.device_verification_url.as_deref(),
            Some("http://127.0.0.1:9999/codex/device")
        );
    }

    #[test]
    fn flow_kind_display_is_stable() {
        assert_eq!(OAuthFlowKind::Pkce.as_str(), "pkce");
        assert_eq!(OAuthFlowKind::DeviceCode.as_str(), "device_code");
        assert_eq!(OAuthFlowKind::Pkce.to_string(), "pkce");
        assert_eq!(OAuthFlowKind::DeviceCode.display_name(), "device code");
        assert!(OAuthFlowKind::Pkce.serializes_snake_case());
    }

    impl OAuthFlowKind {
        /// Test helper: the serde representation is the snake_case id.
        fn serializes_snake_case(&self) -> bool {
            serde_json::to_string(self).ok().as_deref() == Some("\"pkce\"")
        }
    }
}
