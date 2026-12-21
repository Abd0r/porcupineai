//! Interactive login flows driven by the provider catalog.
//!
//! Three flows live behind one state machine:
//!
//! * [`LoginFlow::start_pkce`] — authorization code + PKCE (S256). Binds a
//!   one-shot loopback `TcpListener` on `127.0.0.1`, hands the caller the
//!   authorize URL to open in a browser, then waits for the redirect (or a
//!   manually pasted code / redirect URL) and exchanges it for tokens.
//! * [`LoginFlow::start_device_code`] — RFC 8628 device authorization. The
//!   caller surfaces `user_code` + `verification_uri`, then awaits
//!   [`LoginFlow::wait_for_token`] which polls until approved.
//! * [`LoginFlow::start_api_key`] — validates and stores an API key through
//!   the existing store path.
//!
//! All three end by writing the credential to `$PORCUPINE_RS_HOME/auth.json`
//! via [`AuthStore`], exactly like [`crate::interactive_login`].
//!
//! # Testing / overrides
//!
//! Endpoints come from [`crate::providers`], so a test can point a flow at a
//! local mock server by using [`LoginFlow::with_provider_config`] (see
//! [`OAuthProviderConfig::with_endpoint_rewrite`]). The polling interval and
//! the overall login timeout are injectable through
//! [`LoginFlow::with_poll_interval`] / [`LoginFlow::with_timeout`], and the
//! loopback port/redirect URI can be pinned with [`LoginFlow::with_callback`].

use crate::keychain;
use crate::login::normalize_pasted_key;
use crate::oauth::{
    base64_url_no_pad, generate_pkce, generate_state, pkce_pair_from_verifier, DeviceCodeResponse,
    OAuthClient, PkcePair, TokenSet,
};
use crate::providers::{
    oauth_provider, supports_oauth, OAuthFlowKind, OAuthProviderConfig, TokenBodyFormat,
    DEFAULT_CALLBACK_PATH,
};
use crate::redact::redact_secret;
use crate::resolver::{CredentialResolver, CredentialSource};
use crate::store::{auth_path_in, normalize_provider, AuthStore};
use porcupine_core::{PorcupineError, Result};
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration as StdDuration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Loopback host for the PKCE callback listener. Always IPv4 loopback so a
/// proxy cannot intercept the authorization code.
pub const CALLBACK_HOST: &str = "127.0.0.1";

/// Redirect URI host for a provider's authorize/token requests.
///
/// OpenAI Codex's registered OAuth client (`app_EMoamEEZ73f0CkXaXp7hrann`)
/// requires the exact redirect URI `http://localhost:1455/auth/callback` and
/// rejects `http://127.0.0.1:1455/auth/callback`. Other providers keep the
/// IPv4 loopback literal.
fn redirect_host_for(config: &OAuthProviderConfig) -> &'static str {
    match config.provider.as_str() {
        "openai-codex" => "localhost",
        _ => CALLBACK_HOST,
    }
}

/// Default overall timeout for an interactive login (browser or device).
pub const DEFAULT_LOGIN_TIMEOUT: StdDuration = StdDuration::from_secs(600);

/// Lower bound for a device-code poll interval (RFC 8628 §3.2).
const MIN_POLL_INTERVAL: StdDuration = StdDuration::from_secs(1);

/// How long the callback listener waits for a client request before giving up
/// on that connection (the listener itself keeps accepting until the flow's
/// own timeout).
const CALLBACK_READ_TIMEOUT: StdDuration = StdDuration::from_secs(30);

/// Outcome of one device-code poll attempt.
#[derive(Debug, Clone)]
pub enum DevicePollOutcome {
    /// The flow is still waiting for the user.
    Pending,
    /// `slow_down` — the interval was increased; keep polling.
    SlowDown,
    /// The user approved and the token endpoint returned a token set.
    Authorized(Box<TokenSet>),
    /// Terminal failure reported by the provider.
    Failed(String),
}

/// The authorization code and CSRF state recovered from a browser redirect.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthCode {
    /// The single-use authorization code (a secret).
    pub code: String,
    /// CSRF `state` returned with the code, when the provider echoed it.
    pub state: Option<String>,
}

impl fmt::Debug for AuthCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthCode")
            .field("code", &redact_secret(&self.code))
            .field("state", &self.state)
            .finish()
    }
}

impl fmt::Display for AuthCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The authorization code is single-use but still a secret.
        write!(f, "AuthCode({})", redact_secret(&self.code))
    }
}

impl AuthCode {
    /// Parse the `code`/`state` out of a redirect URL, a `code=…&state=…`
    /// query fragment, a `code#state` pair, or a bare authorization code.
    ///
    /// Mirrors the TS `parseAuthorizationInput` helper so a user can paste
    /// whatever the browser landed on.
    pub fn parse(input: &str) -> Option<Self> {
        let value = input.trim();
        if value.is_empty() {
            return None;
        }
        if value.contains("://") {
            // A URL is only usable when it carries a `code` parameter; a bare
            // URL (or a redirect URL with an `error`) is not an input code.
            let Ok(url) = url::Url::parse(value) else {
                return None;
            };
            let params: std::collections::HashMap<String, String> = url
                .query_pairs()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            return params
                .get("code")
                .filter(|c| !c.trim().is_empty())
                .map(|code| AuthCode {
                    code: code.clone(),
                    state: params.get("state").cloned(),
                });
        }
        if let Some((code, state)) = value.split_once('#') {
            let code = code.trim();
            if !code.is_empty() {
                return Some(AuthCode {
                    code: code.to_string(),
                    state: Some(state.trim().to_string()).filter(|s| !s.is_empty()),
                });
            }
        }
        if value.contains("code=") {
            let params: std::collections::HashMap<String, String> =
                url::Url::parse(&format!("http://localhost/?{value}"))
                    .map(|u| {
                        u.query_pairs()
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
            if let Some(code) = params.get("code").filter(|c| !c.trim().is_empty()) {
                return Some(AuthCode {
                    code: code.clone(),
                    state: params.get("state").cloned(),
                });
            }
            return None;
        }
        Some(AuthCode {
            code: value.to_string(),
            state: None,
        })
    }
}

/// Credential status for one provider, safe to print or send over RPC.
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderStatus {
    /// Canonical provider id.
    pub provider: String,
    /// True when a credential resolves from any source.
    pub configured: bool,
    /// Where the credential came from (`file_store`, `environment`,
    /// `keychain`, `runtime_override`) or `"none"` when unconfigured.
    pub source: String,
    /// True when the provider has an OAuth login flow.
    pub supports_oauth: bool,
    /// Display name for status UI.
    pub display_name: String,
    /// Environment variable that would supply a key, when the provider has one.
    pub env_var: Option<String>,
}

impl fmt::Debug for ProviderStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderStatus")
            .field("provider", &self.provider)
            .field("configured", &self.configured)
            .field("source", &self.source)
            .field("supports_oauth", &self.supports_oauth)
            .field("display_name", &self.display_name)
            .field("env_var", &self.env_var)
            .finish()
    }
}

impl ProviderStatus {
    /// A ready-to-print one-line status, e.g.
    /// `anthropic  configured (file_store)  [oauth]`.
    pub fn summary(&self) -> String {
        let mut line = format!(
            "{}  {} ({})",
            self.provider,
            if self.configured {
                "configured"
            } else {
                "not configured"
            },
            self.source
        );
        if self.supports_oauth {
            line.push_str("  [oauth]");
        }
        line
    }

    /// Secret-free JSON for RPC/log surfaces.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "provider": self.provider,
            "configured": self.configured,
            "source": self.source,
            "supports_oauth": self.supports_oauth,
            "display_name": self.display_name,
            "env_var": self.env_var,
        })
    }
}

/// Step the login machine is currently at.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LoginStage {
    /// Nothing started yet.
    Idle,
    /// PKCE flow is waiting for the browser redirect (or a pasted code).
    WaitingForCallback,
    /// Device flow is waiting for the user to approve the user code.
    WaitingForDeviceApproval,
    /// An authorization code was obtained and is being exchanged.
    ExchangingCode,
    /// Credential was stored.
    Complete,
    /// The flow failed; inspect the error returned by [`LoginFlow::wait_for_token`].
    Failed,
}

impl LoginStage {
    /// Stable machine-readable name.
    pub fn as_str(&self) -> &'static str {
        match self {
            LoginStage::Idle => "idle",
            LoginStage::WaitingForCallback => "waiting_for_callback",
            LoginStage::WaitingForDeviceApproval => "waiting_for_device_approval",
            LoginStage::ExchangingCode => "exchanging_code",
            LoginStage::Complete => "complete",
            LoginStage::Failed => "failed",
        }
    }
}

impl fmt::Display for LoginStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the caller should show the user while a flow is running.
#[derive(Clone, PartialEq, Eq)]
pub enum LoginPrompt {
    /// Open this URL in a browser. `instructions` is a one-line hint.
    Browser { url: String, instructions: String },
    /// Device flow: show the user code and the verification URL.
    DeviceCode {
        user_code: String,
        verification_uri: String,
        verification_uri_complete: Option<String>,
        interval_seconds: u64,
        expires_in_seconds: u64,
    },
    /// Free-form progress notice.
    Progress(String),
}

impl fmt::Debug for LoginPrompt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoginPrompt::Browser { url, instructions } => f
                .debug_struct("LoginPrompt::Browser")
                .field("url", url)
                .field("instructions", instructions)
                .finish(),
            LoginPrompt::DeviceCode {
                user_code,
                verification_uri,
                verification_uri_complete,
                interval_seconds,
                expires_in_seconds,
            } => f
                .debug_struct("LoginPrompt::DeviceCode")
                .field("user_code", user_code)
                .field("verification_uri", verification_uri)
                .field("verification_uri_complete", verification_uri_complete)
                .field("interval_seconds", interval_seconds)
                .field("expires_in_seconds", expires_in_seconds)
                .finish(),
            LoginPrompt::Progress(message) => f
                .debug_struct("LoginPrompt::Progress")
                .field("message", message)
                .finish(),
        }
    }
}

/// A running login flow.
///
/// Created by [`LoginFlow::start_pkce`], [`LoginFlow::start_device_code`] or
/// [`LoginFlow::start_api_key`]; the caller surfaces [`LoginFlow::prompt`] /
/// [`LoginFlow::browser_url`] and then awaits [`LoginFlow::wait_for_token`].
///
/// `Debug` never prints a token, verifier, device code or authorization code.
pub struct LoginFlow {
    config: OAuthProviderConfig,
    client: OAuthClient,
    pkce: Option<PkcePair>,
    state: String,
    stage: LoginStage,
    /// Resolved redirect URI for PKCE flows (`http://127.0.0.1:<port><path>`).
    redirect_uri: Option<String>,
    /// Bound loopback listener for the PKCE callback.
    listener: Option<TcpListener>,
    /// Device-code grant response, set by `start_device_code`.
    device: Option<DeviceCodeResponse>,
    /// Poll interval for device flows.
    poll_interval: StdDuration,
    /// Overall timeout for the interactive wait.
    timeout: StdDuration,
    /// Pre-computed prompts to hand the caller (browser URL or device code).
    prompt: LoginPrompt,
    /// Store path the credential is written to when the flow completes.
    auth_path: PathBuf,
    /// Provider id as it should be stored (config provider id).
    provider: String,
    /// Optional client secret for confidential providers.
    client_secret: Option<String>,
}

impl fmt::Debug for LoginFlow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginFlow")
            .field("provider", &self.provider)
            .field("stage", &self.stage)
            .field("flow", &self.config.flow)
            .field("redirect_uri", &self.redirect_uri)
            .field("poll_interval", &self.poll_interval)
            .field("timeout", &self.timeout)
            .field("prompt", &self.prompt)
            .field("pkce", &self.pkce)
            .field("device", &self.device)
            .field("auth_path", &self.auth_path)
            .finish()
    }
}

impl LoginFlow {
    /// Build the OAuth client for a provider config.
    fn client_for(config: &OAuthProviderConfig) -> OAuthClient {
        let scopes: Vec<&str> = config.scopes.iter().map(String::as_str).collect();
        let authorize = if config.authorize_url.is_empty() {
            // Device-only providers still need a syntactically valid authorize
            // URL for `OAuthClient::new`; it is never used.
            "https://invalid.invalid/authorize"
        } else {
            &config.authorize_url
        };
        let mut client = OAuthClient::new(authorize, &config.token_url, &config.client_id, &scopes)
            .with_token_body_format(config.token_body_format);
        if let Some(url) = config
            .refresh_url
            .as_deref()
            .filter(|u| !u.trim().is_empty())
        {
            client = client.with_refresh_url(url);
        }
        if let Some(device) = &config.device_authorization_url {
            client = client.with_device_authorization_url(device.clone());
        }
        client
    }

    /// Resolve `provider` to a catalog config, or build a minimal config from
    /// the store metadata when the provider has no OAuth flow.
    fn config_for(provider: &str) -> Result<OAuthProviderConfig> {
        if let Some(cfg) = oauth_provider(provider) {
            return Ok(cfg);
        }
        Err(PorcupineError::Auth(format!(
            "provider `{}` has no OAuth configuration (HTTP APIs and API keys are configured \
             without a browser flow)",
            normalize_provider(provider)
        )))
    }

    /// Start a PKCE authorization-code flow for `provider`.
    ///
    /// Binds a loopback listener on `127.0.0.1` (an ephemeral port unless the
    /// provider pins one), builds the authorize URL, and returns a flow the
    /// caller drives with [`LoginFlow::browser_url`] and
    /// [`LoginFlow::wait_for_token`].
    pub async fn start_pkce(home_dir: &Path, provider: &str) -> Result<Self> {
        let config = Self::config_for(provider)?;
        if config.flow != OAuthFlowKind::Pkce {
            return Err(PorcupineError::Auth(format!(
                "provider `{}` uses the {} flow, not the browser PKCE flow",
                config.provider, config.flow
            )));
        }
        Self::start_pkce_with_config(home_dir, config).await
    }

    /// Start a device-code flow for `provider`.
    ///
    /// Requests the device code immediately so the caller can show the user
    /// code right away; polling starts in [`LoginFlow::wait_for_token`].
    pub async fn start_device_code(home_dir: &Path, provider: &str) -> Result<Self> {
        let config = Self::config_for(provider)?;
        if config.flow != OAuthFlowKind::DeviceCode {
            return Err(PorcupineError::Auth(format!(
                "provider `{}` uses the {} flow, not the device-code flow",
                config.provider, config.flow
            )));
        }
        Self::start_device_code_with_config(home_dir, config).await
    }

    /// Start a flow against an explicit [`OAuthProviderConfig`].
    ///
    /// Paths through to the catalog provider id in `provider` by default; this
    /// is how tests point a config at a local mock server.
    pub async fn start(home_dir: &Path, config: OAuthProviderConfig) -> Result<Self> {
        if !config.is_well_formed() {
            return Err(PorcupineError::Auth(format!(
                "OAuth configuration for `{}` is incomplete",
                config.provider
            )));
        }
        match config.flow {
            OAuthFlowKind::Pkce => Self::start_pkce_with_config(home_dir, config).await,
            OAuthFlowKind::DeviceCode => {
                Self::start_device_code_with_config(home_dir, config).await
            }
        }
    }

    /// Start the PKCE flow for an explicit config (used by tests).
    pub async fn start_pkce_with_config(
        home_dir: &Path,
        config: OAuthProviderConfig,
    ) -> Result<Self> {
        let pkce = generate_pkce();
        let state = generate_state();
        let listener = bind_callback_listener(&config).await?;
        let port = listener
            .local_addr()
            .map_err(|e| {
                PorcupineError::Auth(format!("callback listener has no local address: {e}"))
            })?
            .port();
        let path = config
            .callback_path
            .clone()
            .unwrap_or_else(|| DEFAULT_CALLBACK_PATH.to_string());
        let redirect_host = redirect_host_for(&config);
        let redirect_uri = format!("http://{redirect_host}:{port}{path}");

        let client = Self::client_for(&config);
        let mut url = client.authorize_url(&redirect_uri, &pkce, &state);
        // Provider-specific extra authorize parameters (TS `authParams`).
        for (key, value) in &config.extra_authorize_params {
            url = append_query(&url, key, value);
        }

        let prompt = LoginPrompt::Browser {
            url,
            instructions: "Complete login in your browser. If the browser is on another \
                           machine, paste the final redirect URL here."
                .to_string(),
        };

        Ok(LoginFlow {
            provider: config.provider.clone(),
            auth_path: auth_path_in(home_dir),
            client,
            config,
            pkce: Some(pkce),
            state,
            stage: LoginStage::WaitingForCallback,
            redirect_uri: Some(redirect_uri),
            listener: Some(listener),
            device: None,
            poll_interval: MIN_POLL_INTERVAL,
            timeout: DEFAULT_LOGIN_TIMEOUT,
            prompt,
            client_secret: None,
        })
    }

    /// Start the device-code flow for an explicit config (used by tests).
    pub async fn start_device_code_with_config(
        home_dir: &Path,
        config: OAuthProviderConfig,
    ) -> Result<Self> {
        let client = Self::client_for(&config);
        let scope = config.scope_string();
        let device = client.request_device_code(&scope).await?;
        let prompt = LoginPrompt::DeviceCode {
            user_code: device.user_code.clone(),
            verification_uri: device.verification_uri.clone(),
            verification_uri_complete: device.verification_uri_complete.clone(),
            interval_seconds: device.poll_interval_secs(),
            expires_in_seconds: device.expires_in.unwrap_or(900),
        };
        let poll_interval =
            StdDuration::from_secs(device.poll_interval_secs()).max(MIN_POLL_INTERVAL);
        Ok(LoginFlow {
            provider: config.provider.clone(),
            auth_path: auth_path_in(home_dir),
            client,
            config,
            pkce: None,
            state: String::new(),
            stage: LoginStage::WaitingForDeviceApproval,
            redirect_uri: None,
            listener: None,
            device: Some(device),
            poll_interval,
            timeout: DEFAULT_LOGIN_TIMEOUT,
            prompt,
            client_secret: None,
        })
    }

    /// Start an API-key login. The key is validated and stored immediately, so
    /// [`LoginFlow::wait_for_token`] just returns the stored credential.
    pub async fn start_api_key(home_dir: &Path, provider: &str, key: &str) -> Result<Self> {
        let provider = normalize_provider(provider);
        if provider.is_empty() {
            return Err(PorcupineError::Auth(
                "provider name must not be empty".to_string(),
            ));
        }
        let key = normalize_pasted_key(key);
        if key.is_empty() {
            return Err(PorcupineError::Auth(format!(
                "no API key provided for provider `{provider}`"
            )));
        }
        if key.contains('\n') || key.contains('\r') {
            return Err(PorcupineError::Auth(format!(
                "API key for provider `{provider}` must be a single line"
            )));
        }
        let path = auth_path_in(home_dir);
        let mut store = AuthStore::load_at(&path)?;
        store.set_api_key(&provider, &key)?;
        store.save()?;

        // Build a placeholder OAuth client so the struct shape is uniform; it
        // is never used for API-key flows.
        let placeholder = OAuthProviderConfig {
            provider: provider.clone(),
            display_name: String::new(),
            login_label: None,
            flow: OAuthFlowKind::Pkce,
            authorize_url: String::new(),
            token_url: String::new(),
            refresh_url: None,
            client_id: String::new(),
            scopes: Vec::new(),
            extra_authorize_params: Vec::new(),
            extra_headers: Vec::new(),
            callback_path: None,
            callback_port: None,
            device_authorization_url: None,
            device_verification_url: None,
            device_oauth_scope: None,
            token_body_format: TokenBodyFormat::FormUrlEncoded,
        };
        let client = OAuthClient::new(
            "https://invalid.invalid/authorize",
            "https://invalid.invalid/token",
            "",
            &[],
        );
        Ok(LoginFlow {
            provider: provider.clone(),
            auth_path: path,
            client,
            config: placeholder,
            pkce: None,
            state: String::new(),
            stage: LoginStage::Complete,
            redirect_uri: None,
            listener: None,
            device: None,
            poll_interval: MIN_POLL_INTERVAL,
            timeout: DEFAULT_LOGIN_TIMEOUT,
            prompt: LoginPrompt::Progress(format!(
                "Stored API key for {provider} ({})",
                redact_secret(&key)
            )),
            client_secret: None,
        })
    }

    /// Override the device-code polling interval.
    pub fn with_poll_interval(mut self, interval: StdDuration) -> Self {
        // Tests drive real mock servers and want sub-second intervals; the
        // RFC 8628 floor applies to the provider-supplied value, not to an
        // explicit caller override.
        self.poll_interval = interval;
        self
    }

    /// Override the overall login timeout.
    pub fn with_timeout(mut self, timeout: StdDuration) -> Self {
        // `Duration::ZERO` is honoured as "no wait" so a test can assert the
        // timeout path without burning wall time; everything else is floored
        // at the minimum poll interval.
        if timeout.is_zero() {
            self.timeout = StdDuration::ZERO;
        } else {
            self.timeout = timeout.max(MIN_POLL_INTERVAL);
        }
        self
    }

    /// Attach a client secret for confidential providers.
    pub fn with_client_secret(mut self, secret: impl Into<String>) -> Self {
        self.client_secret = Some(secret.into());
        self
    }

    /// Provider id this flow writes to.
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Current machine stage.
    pub fn stage(&self) -> LoginStage {
        self.stage
    }

    /// What the caller should show the user.
    pub fn prompt(&self) -> &LoginPrompt {
        &self.prompt
    }

    /// The authorize URL for browser flows, or `None` for device flows.
    pub fn browser_url(&self) -> Option<&str> {
        match &self.prompt {
            LoginPrompt::Browser { url, .. } => Some(url),
            _ => None,
        }
    }

    /// The user-facing device code + verification URI, or `None` for browser
    /// and API-key flows.
    pub fn device_code(&self) -> Option<(&str, &str)> {
        match &self.prompt {
            LoginPrompt::DeviceCode {
                user_code,
                verification_uri,
                ..
            } => Some((user_code, verification_uri)),
            _ => None,
        }
    }

    /// The loopback redirect URI bound for a PKCE flow.
    pub fn redirect_uri(&self) -> Option<&str> {
        self.redirect_uri.as_deref()
    }

    /// The local loopback address the callback listener is bound to.
    pub fn callback_addr(&self) -> Option<SocketAddr> {
        self.listener.as_ref().and_then(|l| l.local_addr().ok())
    }

    /// The loopback port the callback listener is bound to.
    pub fn callback_port(&self) -> Option<u16> {
        self.callback_addr().map(|a| a.port())
    }

    /// The device-code grant response, for callers that render their own
    /// progress UI while driving [`Self::poll_device_once`].
    pub fn device_response(&self) -> Option<&DeviceCodeResponse> {
        self.device.as_ref()
    }

    /// The provider's static OAuth config (endpoints, scopes, extra params).
    pub fn config(&self) -> &OAuthProviderConfig {
        &self.config
    }

    /// The auth-store path this flow writes to.
    pub fn auth_path(&self) -> &Path {
        &self.auth_path
    }

    /// Await the browser callback until a code arrives or `timeout` elapses.
    ///
    /// Returns `Ok(None)` on timeout so the caller can fall back to a manual
    /// code prompt; returns `Err` for a protocol failure (state mismatch,
    /// provider error, malformed request).
    pub async fn wait_for_callback(&mut self) -> Result<Option<AuthCode>> {
        let Some(listener) = self.listener.as_ref() else {
            return Err(PorcupineError::Auth(
                "this flow has no callback listener (device-code or API-key flow)".into(),
            ));
        };
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                self.stage = LoginStage::WaitingForCallback;
                return Ok(None);
            }
            let accept = tokio::time::timeout(remaining, listener.accept()).await;
            let Ok(accepted) = accept else {
                return Ok(None);
            };
            let (mut stream, _peer) = accepted.map_err(|e| {
                PorcupineError::Auth(format!("callback listener accept failed: {e}"))
            })?;
            let request = read_http_request(&mut stream).await;
            let Some(request) = request else {
                continue;
            };
            match parse_callback_request(&request) {
                CallbackOutcome::Ignored => continue,
                CallbackOutcome::Code { code, state } => {
                    if state.as_deref() != Some(self.state.as_str()) {
                        let _ = write_http_response(
                            &mut stream,
                            400,
                            "text/html; charset=utf-8",
                            &error_page("Authentication rejected: OAuth state mismatch."),
                        )
                        .await;
                        return Err(PorcupineError::Auth(
                            "OAuth state mismatch or missing state in the authorization callback"
                                .into(),
                        ));
                    }
                    let _ = write_http_response(
                        &mut stream,
                        200,
                        SUCCESS_HTML,
                        &success_page("Authentication completed. You can close this window."),
                    )
                    .await;
                    self.stage = LoginStage::ExchangingCode;
                    return Ok(Some(AuthCode { code, state }));
                }
                CallbackOutcome::Denied { error } => {
                    let _ = write_http_response(
                        &mut stream,
                        400,
                        "text/html; charset=utf-8",
                        &error_page(&format!("Authentication did not complete: {error}")),
                    )
                    .await;
                    return Err(PorcupineError::Auth(format!(
                        "provider rejected the authorization request: {error}"
                    )));
                }
                CallbackOutcome::BadRequest { reason } => {
                    let _ = write_http_response(
                        &mut stream,
                        400,
                        "text/html; charset=utf-8",
                        &error_page(&reason),
                    )
                    .await;
                    continue;
                }
            }
        }
    }

    /// Complete a PKCE flow using a manually pasted authorization code or
    /// redirect URL (the fallback for headless / remote browsers).
    pub fn submit_manual_code(&mut self, input: &str) -> Result<AuthCode> {
        let parsed = AuthCode::parse(input).ok_or_else(|| {
            PorcupineError::Auth("could not find an authorization code in the pasted input".into())
        })?;
        if let Some(state) = parsed.state.as_deref() {
            if state != self.state {
                return Err(PorcupineError::Auth("OAuth state mismatch".into()));
            }
        }
        self.stage = LoginStage::ExchangingCode;
        Ok(parsed)
    }

    /// Run the flow to completion and store the credential.
    ///
    /// For PKCE flows this awaits the loopback callback; if the wait times out
    /// it returns a timeout error — call [`LoginFlow::wait_for_callback`],
    /// [`LoginFlow::submit_manual_code`] and [`LoginFlow::exchange_code`]
    /// yourself for a manual-code fallback.
    pub async fn wait_for_token(&mut self) -> Result<TokenSet> {
        match self.stage {
            LoginStage::Complete => self.stored_token(),
            LoginStage::WaitingForCallback => {
                let code = self.wait_for_callback().await?.ok_or_else(|| {
                    PorcupineError::Timeout(format!(
                        "no authorization callback within {}s",
                        self.timeout.as_secs()
                    ))
                })?;
                self.exchange_code(&code.code).await
            }
            LoginStage::WaitingForDeviceApproval => self.poll_device().await,
            LoginStage::ExchangingCode => Err(PorcupineError::Auth(
                "an authorization code is pending; call exchange_code() with it".into(),
            )),
            LoginStage::Idle | LoginStage::Failed => Err(PorcupineError::Auth(
                "login flow is not waiting for a token".into(),
            )),
        }
    }

    /// Exchange an authorization code for tokens and store them.
    pub async fn exchange_code(&mut self, code: &str) -> Result<TokenSet> {
        let pkce = self.pkce.clone().ok_or_else(|| {
            PorcupineError::Auth("this flow has no PKCE verifier to exchange with".into())
        })?;
        let redirect = self.redirect_uri.clone().ok_or_else(|| {
            PorcupineError::Auth("this flow has no redirect URI to exchange with".into())
        })?;
        if let Some(secret) = &self.client_secret {
            self.client = self.client.clone().with_client_secret(secret.clone());
        }
        self.stage = LoginStage::ExchangingCode;
        let tokens = match self
            .client
            .exchange_code(code, &redirect, &pkce.verifier)
            .await
        {
            Ok(tokens) => tokens,
            Err(err) => {
                self.stage = LoginStage::Failed;
                return Err(err);
            }
        };
        self.store_tokens(&tokens)?;
        self.stage = LoginStage::Complete;
        Ok(tokens)
    }

    /// Poll the device token endpoint until the user approves, the code
    /// expires, or the flow's timeout elapses.
    pub async fn poll_device(&mut self) -> Result<TokenSet> {
        let device = self.device.clone().ok_or_else(|| {
            PorcupineError::Auth("this flow has no device code to poll with".into())
        })?;
        if let Some(secret) = &self.client_secret {
            self.client = self.client.clone().with_client_secret(secret.clone());
        }
        self.stage = LoginStage::WaitingForDeviceApproval;
        let tokens = match self
            .client
            .poll_device_token_with_interval(&device.device_code, self.poll_interval, self.timeout)
            .await
        {
            Ok(tokens) => tokens,
            Err(err) => {
                self.stage = LoginStage::Failed;
                return Err(err);
            }
        };
        self.store_tokens(&tokens)?;
        self.stage = LoginStage::Complete;
        Ok(tokens)
    }

    /// One poll attempt against the device token endpoint, for callers that
    /// want to drive the polling loop (progress UI, cancellation) themselves.
    ///
    /// `Ok(Some(tokens))` when authorized (the credential is stored),
    /// `Ok(None)` while the user has not approved yet.
    pub async fn poll_device_once(&mut self) -> Result<Option<TokenSet>> {
        let device = self.device.clone().ok_or_else(|| {
            PorcupineError::Auth("this flow has no device code to poll with".into())
        })?;
        let outcome = self.client.poll_device_once(&device.device_code).await?;
        match outcome {
            DevicePollOutcome::Pending => Ok(None),
            DevicePollOutcome::SlowDown => {
                self.poll_interval =
                    (self.poll_interval + StdDuration::from_secs(5)).max(MIN_POLL_INTERVAL);
                Ok(None)
            }
            DevicePollOutcome::Authorized(tokens) => {
                let tokens = *tokens;
                self.store_tokens(&tokens)?;
                self.stage = LoginStage::Complete;
                Ok(Some(tokens))
            }
            DevicePollOutcome::Failed(message) => {
                self.stage = LoginStage::Failed;
                Err(PorcupineError::Auth(message))
            }
        }
    }

    /// Suggested poll interval for a caller driving [`Self::poll_device_once`].
    pub fn poll_interval(&self) -> StdDuration {
        self.poll_interval
    }

    /// Read back the stored token for a completed flow.
    fn stored_token(&self) -> Result<TokenSet> {
        let store = AuthStore::load_at(&self.auth_path)?;
        let key = store.get_api_key(&self.provider).ok_or_else(|| {
            PorcupineError::Auth(format!(
                "no credential stored for provider `{}`",
                self.provider
            ))
        })?;
        Ok(TokenSet {
            access_token: key.to_string(),
            refresh_token: None,
            expires_at: None,
            token_type: "Bearer".to_string(),
        })
    }

    /// Persist the OAuth credential into the file store.
    ///
    /// Two writes for the same credential, deliberately:
    ///
    /// * the `api_keys` entry is the value the rest of the runtime resolves
    ///   (and what every earlier build wrote), and
    /// * the `oauth` entry carries the refresh token and expiry so
    ///   [`crate::resolver::CredentialResolver`] can transparently refresh an
    ///   expiring token.
    fn store_tokens(&mut self, tokens: &TokenSet) -> Result<()> {
        let mut store = AuthStore::load_at(&self.auth_path)?;
        store.set_api_key(&self.provider, &tokens.access_token)?;
        store.set_oauth(
            &self.provider,
            crate::store::StoredOAuthCredential::from_token_set(tokens),
        )?;
        store.save()?;
        tracing::info!(
            provider = %self.provider,
            path = %self.auth_path.display(),
            token = %redact_secret(&tokens.access_token),
            "stored OAuth credential"
        );
        Ok(())
    }
}

/// Append a query parameter to a URL string without re-encoding existing
/// parameters.
fn append_query(url: &str, key: &str, value: &str) -> String {
    let separator = if url.contains('?') { '&' } else { '?' };
    format!(
        "{url}{separator}{}={}",
        percent_encode(key),
        percent_encode(value)
    )
}

/// URL-safe base64 without padding — used to build a deterministic
/// authorization code for tests and to encode PKCE challenges for callers.
pub fn encode_url_safe_no_pad(bytes: &[u8]) -> String {
    base64_url_no_pad(bytes)
}

/// Percent-encode a query component (RFC 3986 unreserved set only).
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            other => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}

/// Bind the loopback callback listener for a PKCE flow.
async fn bind_callback_listener(config: &OAuthProviderConfig) -> Result<TcpListener> {
    let addr = format!("{CALLBACK_HOST}:{}", config.callback_port.unwrap_or(0));
    TcpListener::bind(&addr).await.map_err(|e| {
        PorcupineError::Auth(format!(
            "cannot bind the OAuth callback listener on {addr}: {e}"
        ))
    })
}

/// What a callback request turned out to be.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CallbackOutcome {
    /// Not a request for the callback path (favicon, etc.) — keep waiting.
    Ignored,
    /// Authorization code (+ optional state) recovered.
    Code { code: String, state: Option<String> },
    /// Provider reported an authorization error.
    Denied { error: String },
    /// Malformed callback (missing code).
    BadRequest { reason: String },
}

/// Read one HTTP request (headers + body) from a loopback client.
async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    let deadline = tokio::time::Instant::now() + CALLBACK_READ_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let read = tokio::time::timeout(remaining, stream.read(&mut chunk)).await;
        match read {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
                if buf.len() > 16 * 1024 {
                    break;
                }
            }
            _ => return None,
        }
    }
    if buf.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).to_string())
}

/// Classify a raw HTTP request against the callback contract.
fn parse_callback_request(raw: &str) -> CallbackOutcome {
    let request_line = raw.lines().next().unwrap_or("").trim();
    let mut parts = request_line.split_whitespace();
    let _method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let Ok(url) = url::Url::parse(&format!("http://localhost{target}")) else {
        return CallbackOutcome::BadRequest {
            reason: "callback request was not a valid URL".to_string(),
        };
    };
    let params: std::collections::HashMap<String, String> = url
        .query_pairs()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    if !params.contains_key("code") && !params.contains_key("error") {
        return CallbackOutcome::Ignored;
    }
    if let Some(error) = params.get("error").filter(|e| !e.trim().is_empty()) {
        return CallbackOutcome::Denied {
            error: error.clone(),
        };
    }
    match params.get("code").filter(|c| !c.trim().is_empty()) {
        Some(code) => CallbackOutcome::Code {
            code: code.clone(),
            state: params.get("state").cloned(),
        },
        None => CallbackOutcome::BadRequest {
            reason: "callback was missing the authorization code".to_string(),
        },
    }
}

async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status} {}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n\
         cache-control: no-store\r\nconnection: close\r\n\r\n{body}",
        if status == 200 { "OK" } else { "Bad Request" },
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await
}

const SUCCESS_HTML: &str = "text/html; charset=utf-8";

fn success_page(message: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Porcupine</title></head>\
         <body style=\"font-family:system-ui;padding:2rem\"><h2>{message}</h2></body></html>"
    )
}

fn error_page(message: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Porcupine</title></head>\
         <body style=\"font-family:system-ui;padding:2rem\"><h2>Authentication failed</h2>\
         <p>{message}</p></body></html>"
    )
}

/// Remove a provider's stored credential (logout).
///
/// Deletes the entry from `$PORCUPINE_RS_HOME/auth.json` and, when the
/// `keychain` feature is compiled in and holds a matching entry, the keychain
/// item too. Removing a provider with nothing stored is not an error.
///
/// Returns `Ok(true)` when something was removed.
pub async fn logout(home_dir: &Path, provider: &str) -> Result<bool> {
    let provider = normalize_provider(provider);
    if provider.is_empty() {
        return Err(PorcupineError::Auth(
            "provider name must not be empty".to_string(),
        ));
    }
    let path = auth_path_in(home_dir);
    let mut store = AuthStore::load_at(&path)?;
    let mut removed = false;
    if store.get_api_key(&provider).is_some() {
        store.remove_api_key(&provider)?;
        removed = true;
    }
    if store.get_oauth(&provider).is_some() {
        store.remove_oauth(&provider)?;
        removed = true;
    }
    if removed {
        store.save()?;
    }
    // Best-effort keychain cleanup: any failure is logged, not fatal, because
    // the file store is the authoritative source.
    match keychain::delete(&provider) {
        Ok(()) => {}
        Err(err) if err.contains("not compiled in") => {}
        Err(err) => {
            tracing::debug!(
                provider = %provider,
                error = %err,
                "keychain delete failed during logout; continuing"
            );
        }
    }
    tracing::info!(provider = %provider, removed, "logged out provider");
    Ok(removed)
}

/// Build credential status rows for a set of catalog providers.
///
/// One row per provider (deduped, input order preserved). `configured` and
/// `source` come from the same precedence the runtime uses: file store,
/// keychain, environment. No secret is ever included.
pub async fn list_provider_statuses(catalog_providers: &[String]) -> Vec<ProviderStatus> {
    list_provider_statuses_at_path(&crate::store::default_auth_path(), catalog_providers).await
}

/// Like [`list_provider_statuses`] but rooted at an explicit home directory
/// (the auth file is `<home_dir>/auth.json`).
pub async fn list_provider_statuses_for_home(
    home_dir: &Path,
    catalog_providers: &[String],
) -> Vec<ProviderStatus> {
    list_provider_statuses_at_path(&auth_path_in(home_dir), catalog_providers).await
}

/// Like [`list_provider_statuses`] but rooted at an explicit auth-store file.
pub async fn list_provider_statuses_at_path(
    auth_path: &Path,
    catalog_providers: &[String],
) -> Vec<ProviderStatus> {
    let resolver =
        CredentialResolver::with_store(AuthStore::load_at(auth_path).unwrap_or_else(|_| {
            let mut store = AuthStore::new_empty();
            store.set_path(auth_path);
            store
        }))
        .with_keychain(crate::keychain::feature_enabled());
    let mut out = Vec::with_capacity(catalog_providers.len());
    let mut seen: Vec<String> = Vec::new();
    for raw in catalog_providers {
        let provider = normalize_provider(raw);
        if provider.is_empty() || seen.contains(&provider) {
            continue;
        }
        seen.push(provider.clone());
        let resolved = resolver.resolve(&provider).await;
        let (configured, source) = match &resolved {
            Some(cred) => (true, cred.source.as_str().to_string()),
            None => (false, "none".to_string()),
        };
        out.push(ProviderStatus {
            provider: provider.clone(),
            configured,
            source,
            supports_oauth: supports_oauth(&provider),
            display_name: crate::providers::provider_display_name(&provider),
            env_var: crate::providers::api_key_env(&provider).map(str::to_string),
        });
    }
    out
}

/// Convenience: build the PKCE authorize URL for an explicit verifier, state
/// and redirect URI. Exposed for tests and for callers that persist a verifier
/// and resume a flow later.
pub fn build_authorize_url(
    config: &OAuthProviderConfig,
    redirect_uri: &str,
    verifier: &str,
    state: &str,
) -> String {
    let pkce = pkce_pair_from_verifier(verifier);
    let client = LoginFlow::client_for(config);
    let mut url = client.authorize_url(redirect_uri, &pkce, state);
    for (key, value) in &config.extra_authorize_params {
        url = append_query(&url, key, value);
    }
    url
}

/// Deterministic PKCE verifier for a given seed (test helper that stays
/// stable across platforms). Wraps [`crate::oauth::deterministic_verifier`].
pub fn deterministic_verifier(seed: &str) -> String {
    crate::oauth::deterministic_verifier(seed)
}

/// The base64url (no padding) encoding of a PKCE challenge, re-exported so
/// tests and RPC clients can compute one without reaching into `oauth`.
pub fn encode_challenge(bytes: &[u8]) -> String {
    base64_url_no_pad(bytes)
}

/// Resolve a stored credential's source label for status output.
///
/// Returns `"none"` for unconfigured providers.
pub fn source_label(credential: Option<&crate::resolver::ResolvedCredential>) -> &'static str {
    match credential {
        Some(cred) => match cred.source {
            CredentialSource::RuntimeOverride => CredentialSource::RuntimeOverride.as_str(),
            CredentialSource::FileStore => CredentialSource::FileStore.as_str(),
            CredentialSource::Keychain => CredentialSource::Keychain.as_str(),
            CredentialSource::Environment => CredentialSource::Environment.as_str(),
        },
        None => "none",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{
        anthropic_oauth, github_copilot_oauth, openai_codex_oauth, ANTHROPIC_CLIENT_ID,
    };
    use crate::test_support::{env_lock_async, EnvGuard};
    use serde_json::json;
    use std::io::Read as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A tiny local HTTP server backed by a `TcpListener` that answers a
    /// scripted list of (status, body) responses and records each raw request.
    struct MockHttp {
        base: String,
        requests: Arc<std::sync::Mutex<Vec<String>>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockHttp {
        fn start(responses: Vec<(u16, String)>) -> Self {
            use std::net::TcpListener;
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
            let addr = listener.local_addr().expect("addr");
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorded = Arc::clone(&requests);
            let handle = std::thread::spawn(move || {
                let _ = listener.set_nonblocking(true);
                let mut queue: std::collections::VecDeque<(u16, String)> =
                    responses.into_iter().collect();
                while let Some((status, body)) = queue.pop_front() {
                    // `Drop` joins this thread, so it must not outlive an idle
                    // server by much: a flow that never connects should be
                    // reflected quickly rather than blocking the test.
                    let deadline =
                        std::time::Instant::now() + std::time::Duration::from_millis(150);
                    let mut stream = loop {
                        match listener.accept() {
                            Ok((stream, _)) => break Some(stream),
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                if std::time::Instant::now() >= deadline {
                                    break None;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(5));
                            }
                            Err(_) => break None,
                        }
                    };
                    let Some(mut stream) = stream.take() else {
                        // Nobody connected in time: stop serving rather than
                        // dropping a scripted response a later flow may need.
                        return;
                    };
                    let _ = stream.set_nonblocking(false);
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    let mut header_end = None;
                    loop {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if header_end.is_none() {
                                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        header_end = Some(pos + 4);
                                    }
                                }
                                if let Some(end) = header_end {
                                    let headers =
                                        String::from_utf8_lossy(&buf[..end]).to_lowercase();
                                    let len = headers
                                        .lines()
                                        .find_map(|l| {
                                            l.strip_prefix("content-length:")
                                                .and_then(|v| v.trim().parse::<usize>().ok())
                                        })
                                        .unwrap_or(0);
                                    if buf.len() >= end + len {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    recorded
                        .lock()
                        .expect("recorded requests")
                        .push(String::from_utf8_lossy(&buf).to_string());
                    use std::io::Write as _;
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            });
            MockHttp {
                base: format!("http://{addr}"),
                requests,
                handle: Some(handle),
            }
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().expect("requests").clone()
        }

        fn join(&mut self) {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for MockHttp {
        fn drop(&mut self) {
            self.join();
        }
    }

    /// The RFC 8628 device-authorization response every device-flow test
    /// answers with first (the mock server serves one response per request).
    fn device_code_response() -> serde_json::Value {
        json!({
            "device_code": "device-code-from-server-1234",
            "user_code": "WDJB-MJHT",
            "verification_uri": "https://github.com/login/device",
            "expires_in": 900,
            "interval": 5
        })
    }

    /// Clamp a flow's timeout so a test that never gets its scripted response
    /// fails fast instead of hanging on the default ten-minute budget.
    fn fast_timeout(flow: &mut LoginFlow) {
        flow.timeout = StdDuration::from_secs(10);
    }

    /// Point a provider config at a mock server origin and bind an ephemeral
    /// loopback port (the pinned ports of the real providers are
    /// machine-global, so two flows — or two test threads — cannot share one).
    fn mock_config(config: &OAuthProviderConfig, base: &str) -> OAuthProviderConfig {
        let mut cfg = point_at(config, base);
        cfg.callback_port = None;
        cfg
    }

    /// Point a provider config at a mock server origin, keeping its paths.
    fn point_at(config: &OAuthProviderConfig, base: &str) -> OAuthProviderConfig {
        config.with_endpoint_rewrite(|url| match url::Url::parse(url) {
            Ok(mut parsed) => {
                if let Ok(replacement) = url::Url::parse(base) {
                    let _ = parsed.set_scheme(replacement.scheme());
                    let _ = parsed.set_host(replacement.host_str());
                    let _ = parsed.set_port(replacement.port());
                }
                parsed.to_string()
            }
            Err(_) => url.to_string(),
        })
    }

    #[test]
    fn auth_code_parses_redirect_url_query_fragment_and_bare_code() {
        let parsed =
            AuthCode::parse("http://127.0.0.1:1455/auth/callback?code=abc&state=xyz").expect("url");
        assert_eq!(parsed.code, "abc");
        assert_eq!(parsed.state.as_deref(), Some("xyz"));

        let parsed = AuthCode::parse("abc#xyz").expect("fragment");
        assert_eq!(parsed.code, "abc");
        assert_eq!(parsed.state.as_deref(), Some("xyz"));

        let parsed = AuthCode::parse("code=abc&state=xyz").expect("query");
        assert_eq!(parsed.code, "abc");
        assert_eq!(parsed.state.as_deref(), Some("xyz"));

        let parsed = AuthCode::parse("  just-a-code  ").expect("bare");
        assert_eq!(parsed.code, "just-a-code");
        assert_eq!(parsed.state, None);

        assert!(AuthCode::parse("   ").is_none());
        assert!(AuthCode::parse("http://x/cb").is_none());
    }

    #[test]
    fn auth_code_debug_redacts_the_code() {
        let code = AuthCode {
            code: "authorization-code-1234567890abcdef".to_string(),
            state: Some("state-value".to_string()),
        };
        let debug = format!("{code:?}");
        assert!(
            !debug.contains("authorization-code-1234567890abcdef"),
            "{debug}"
        );
        let display = code.to_string();
        assert!(
            !display.contains("authorization-code-1234567890abcdef"),
            "{display}"
        );
    }

    #[test]
    fn dead_endpoint_config_is_rejected_before_any_io() {
        let cfg = OAuthProviderConfig {
            provider: "broken".to_string(),
            display_name: String::new(),
            login_label: None,
            flow: OAuthFlowKind::Pkce,
            authorize_url: String::new(),
            token_url: "https://example.invalid/token".to_string(),
            refresh_url: None,
            client_id: "cid".to_string(),
            scopes: Vec::new(),
            extra_authorize_params: Vec::new(),
            extra_headers: Vec::new(),
            callback_path: None,
            callback_port: None,
            device_authorization_url: None,
            device_verification_url: None,
            device_oauth_scope: None,
            token_body_format: TokenBodyFormat::FormUrlEncoded,
        };
        assert!(!cfg.is_well_formed());
        let dir = tempfile::tempdir().expect("temp dir");
        let err = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(LoginFlow::start(dir.path(), cfg))
            .expect_err("malformed config");
        assert!(err.to_string().contains("incomplete"), "{err}");
    }

    #[test]
    fn pke_authorize_url_contains_pkce_params_and_provider_extras() {
        let cfg = openai_codex_oauth();
        let url = build_authorize_url(
            &cfg,
            "http://127.0.0.1:1455/auth/callback",
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            "state-abc",
        );
        let parsed = url::Url::parse(&url).expect("url");
        let params: std::collections::HashMap<String, String> = parsed
            .query_pairs()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(
            params.get("response_type").map(String::as_str),
            Some("code")
        );
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some("app_EMoamEEZ73f0CkXaXp7hrann")
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(
            params.get("code_challenge").map(String::as_str),
            Some("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM")
        );
        assert_eq!(params.get("state").map(String::as_str), Some("state-abc"));
        assert_eq!(
            params.get("scope").map(String::as_str),
            Some("openid profile email offline_access")
        );
        assert_eq!(
            params.get("codex_cli_simplified_flow").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            params.get("originator").map(String::as_str),
            Some("porcupine")
        );
    }

    #[tokio::test]
    async fn start_pkce_binds_loopback_and_surfaces_an_authorize_url() {
        let dir = tempfile::tempdir().expect("temp dir");
        let flow = LoginFlow::start_pkce(dir.path(), "anthropic")
            .await
            .expect("start");
        let url = flow.browser_url().expect("browser url");
        assert!(
            url.starts_with("https://claude.ai/oauth/authorize?"),
            "{url}"
        );
        assert!(url.contains("code_challenge_method=S256"), "{url}");
        assert!(url.contains("code=true"), "{url}");
        let redirect = flow.redirect_uri().expect("redirect uri");
        assert!(redirect.starts_with("http://127.0.0.1:"), "{redirect}");
        assert!(redirect.ends_with("/callback"), "{redirect}");
        let port = flow.callback_port().expect("bound port");
        assert!(port > 0);
        // The redirect URI must embed the bound port.
        assert!(redirect.contains(&port.to_string()), "{redirect}");
        assert_eq!(flow.stage(), LoginStage::WaitingForCallback);
        assert_eq!(flow.provider(), "anthropic");
        assert!(flow.device_code().is_none());
    }

    #[tokio::test]
    async fn start_device_code_requests_a_device_code_and_surfaces_it() {
        // An ephemeral port + a fresh flow keeps this test independent of any
        // other flow that might still be listening on the provider's pinned
        // port.
        let server = MockHttp::start(vec![
            (200, device_code_response().to_string()),
            (
                200,
                json!({"access_token": "gho_device_token_abcdefghijklmnop"}).to_string(),
            ),
        ]);
        let cfg = mock_config(&github_copilot_oauth(), &server.base);
        let dir = tempfile::tempdir().expect("temp dir");
        let flow = LoginFlow::start_device_code_with_config(dir.path(), cfg)
            .await
            .expect("device flow");
        assert_eq!(flow.stage(), LoginStage::WaitingForDeviceApproval);
        let (user_code, uri) = flow.device_code().expect("device code");
        assert_eq!(user_code, "WDJB-MJHT");
        assert_eq!(uri, "https://github.com/login/device");
        assert!(flow.browser_url().is_none());
        assert_eq!(flow.poll_interval(), StdDuration::from_secs(5));
        let requests = server.requests();
        assert!(requests[0].starts_with("POST "), "{}", requests[0]);
        assert!(
            requests[0].contains("client_id=Iv1.b507a08c87ecfe98"),
            "{}",
            requests[0]
        );
        assert!(requests[0].contains("read%3Auser") || requests[0].contains("read:user"));
    }

    #[tokio::test]
    async fn poll_device_code_flow_pends_then_completes_and_saves() {
        let server = MockHttp::start(vec![
            (200, device_code_response().to_string()),
            (400, json!({"error": "authorization_pending"}).to_string()),
            (400, json!({"error": "authorization_pending"}).to_string()),
            (
                200,
                json!({
                    "access_token": "gho_device_token_abcdefghijklmnop",
                    "token_type": "bearer",
                    "scope": "read:user"
                })
                .to_string(),
            ),
        ]);
        let cfg = mock_config(&github_copilot_oauth(), &server.base);
        let dir = tempfile::tempdir().expect("temp dir");
        let mut flow = LoginFlow::start_device_code_with_config(dir.path(), cfg)
            .await
            .expect("device flow");
        fast_timeout(&mut flow);
        // The device authorization response carries `interval: 5`; shorten it
        // so pending -> approved takes milliseconds.
        flow = flow.with_poll_interval(StdDuration::from_millis(50));
        let tokens = flow.wait_for_token().await.expect("device token");
        assert_eq!(tokens.access_token, "gho_device_token_abcdefghijklmnop");
        assert_eq!(flow.stage(), LoginStage::Complete);
        // The credential is persisted and readable back.
        let store = AuthStore::load_at(&dir.path().join("auth.json")).expect("load");
        assert_eq!(
            store.get_api_key("github-copilot"),
            Some("gho_device_token_abcdefghijklmnop")
        );
        // The token endpoint saw the device grant.
        let requests = server.requests();
        assert!(
            requests
                .iter()
                .any(|r| r.contains("grant_type=urn") && r.contains("device_code=")),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn device_flow_stops_on_authorization_denied() {
        let server = MockHttp::start(vec![
            (200, device_code_response().to_string()),
            (
                400,
                json!({"error": "access_denied", "error_description": "user denied"}).to_string(),
            ),
        ]);
        let cfg = mock_config(&github_copilot_oauth(), &server.base);
        let dir = tempfile::tempdir().expect("temp dir");
        let mut flow = LoginFlow::start_device_code_with_config(dir.path(), cfg)
            .await
            .expect("device flow");
        fast_timeout(&mut flow);
        let err = flow.wait_for_token().await.expect_err("denied");
        assert!(err.to_string().contains("access_denied"), "{err}");
        assert_eq!(flow.stage(), LoginStage::Failed);
        let store = AuthStore::load_at(&dir.path().join("auth.json")).expect("load");
        assert!(store.is_empty());
    }

    #[tokio::test]
    async fn pkce_code_exchange_posts_the_verifier_and_saves_the_token() {
        let server = MockHttp::start(vec![(
            200,
            json!({
                "access_token": "sk-ant-oat01-access-token-abcdefghijkl",
                "refresh_token": "sk-ant-ort01-refresh-token-abcdefghijkl",
                "expires_in": 3600,
                "token_type": "Bearer"
            })
            .to_string(),
        )]);

        let cfg = mock_config(&anthropic_oauth(), &server.base);
        let dir = tempfile::tempdir().expect("temp dir");
        let mut flow = LoginFlow::start_pkce_with_config(dir.path(), cfg)
            .await
            .expect("start");
        fast_timeout(&mut flow);
        let redirect = flow.redirect_uri().expect("redirect").to_string();
        let verifier = flow.pkce.as_ref().expect("pkce").verifier.clone();
        assert!(!verifier.is_empty());

        let tokens = flow.exchange_code("auth-code-123").await.expect("exchange");
        assert_eq!(
            tokens.access_token,
            "sk-ant-oat01-access-token-abcdefghijkl"
        );
        assert_eq!(
            tokens.refresh_token.as_deref(),
            Some("sk-ant-ort01-refresh-token-abcdefghijkl")
        );
        assert_eq!(flow.stage(), LoginStage::Complete);

        // The token is stored under the provider id.
        let store = AuthStore::load_at(&dir.path().join("auth.json")).expect("load");
        assert_eq!(
            store.get_api_key("anthropic"),
            Some("sk-ant-oat01-access-token-abcdefghijkl")
        );

        // The token endpoint got the PKCE verifier and redirect URI.
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let raw = &requests[0];
        assert!(raw.starts_with("POST "), "{raw}");
        // Anthropic's token endpoint takes a JSON object body
        // (`packages/ai/src/auth/oauth/anthropic.ts` posts `JSON.stringify`).
        assert!(
            raw.to_ascii_lowercase()
                .contains("content-type: application/json"),
            "{raw}"
        );
        let body = raw.split("\r\n\r\n").nth(1).unwrap_or("");
        let parsed: serde_json::Value =
            serde_json::from_str(body).unwrap_or_else(|e| panic!("body must be JSON: {e}: {body}"));
        assert_eq!(parsed["grant_type"], "authorization_code");
        assert_eq!(parsed["code"], "auth-code-123");
        assert_eq!(parsed["code_verifier"], verifier.as_str());
        assert_eq!(parsed["client_id"], ANTHROPIC_CLIENT_ID);
        let redirect_uri = parsed["redirect_uri"].as_str().expect("redirect_uri");
        assert!(redirect_uri.contains("127.0.0.1"), "{redirect_uri}");
        assert_eq!(redirect_uri, redirect);
    }

    #[tokio::test]
    async fn pkce_code_exchange_uses_form_encoding_for_standard_providers() {
        let server = MockHttp::start(vec![(
            200,
            json!({
                "access_token": "codex-access-token-abcdefghijkl",
                "refresh_token": "codex-refresh-token-abcdefghijkl",
                "expires_in": 3600
            })
            .to_string(),
        )]);

        // `openai-codex` posts `application/x-www-form-urlencoded` bodies.
        let cfg = mock_config(&openai_codex_oauth(), &server.base);
        assert_eq!(
            cfg.token_body_format,
            crate::providers::TokenBodyFormat::FormUrlEncoded
        );
        let dir = tempfile::tempdir().expect("temp dir");
        let mut flow = LoginFlow::start_pkce_with_config(dir.path(), cfg)
            .await
            .expect("start");
        fast_timeout(&mut flow);
        let verifier = flow.pkce.as_ref().expect("pkce").verifier.clone();
        flow.exchange_code("codex-code-789")
            .await
            .expect("exchange");

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let raw = &requests[0];
        let lowered = raw.to_ascii_lowercase();
        assert!(
            lowered.contains("content-type: application/x-www-form-urlencoded"),
            "{raw}"
        );
        assert!(
            !lowered.contains("application/json\r\n") || lowered.contains("accept"),
            "{raw}"
        );
        assert!(raw.contains("grant_type=authorization_code"), "{raw}");
        assert!(raw.contains("code=codex-code-789"), "{raw}");
        assert!(raw.contains(&format!("code_verifier={verifier}")), "{raw}");
        let body = raw.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(
            serde_json::from_str::<serde_json::Value>(body).is_err(),
            "form-encoded body must not be JSON: {body}"
        );
    }

    #[tokio::test]
    async fn pkce_callback_listener_completes_the_flow_over_http() {
        let server = MockHttp::start(vec![(
            200,
            json!({"access_token": "sk-ant-oat01-access-token-abcdefghijkl"}).to_string(),
        )]);
        let cfg = mock_config(&anthropic_oauth(), &server.base);
        let dir = tempfile::tempdir().expect("temp dir");
        let mut flow = LoginFlow::start_pkce_with_config(dir.path(), cfg)
            .await
            .expect("start");
        fast_timeout(&mut flow);
        let port = flow.callback_port().expect("port");
        let state = flow.state.clone();

        // Simulate the browser redirect landing on the loopback listener.
        let browser = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("connect");
            let request = format!(
                "GET /callback?code=browser-code-456&state={state} HTTP/1.1\r\n\
                 Host: 127.0.0.1\r\n\r\n"
            );
            stream.write_all(request.as_bytes()).await.expect("write");
            stream.flush().await.expect("flush");
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.ok();
            String::from_utf8_lossy(&buf).to_string()
        });

        let tokens = flow.wait_for_token().await.expect("callback flow");
        assert_eq!(
            tokens.access_token,
            "sk-ant-oat01-access-token-abcdefghijkl"
        );
        assert_eq!(flow.stage(), LoginStage::Complete);
        let response = browser.await.expect("browser task");
        assert!(response.contains("200 OK"), "{response}");
        assert!(response.contains("Authentication completed"), "{response}");
        let requests = server.requests();
        // Anthropic posts a JSON body, so the code appears as a JSON field.
        assert!(
            requests[0].contains("\"code\":\"browser-code-456\""),
            "{}",
            requests[0]
        );
    }

    #[tokio::test]
    async fn pkce_callback_rejects_a_state_mismatch() {
        let dir = tempfile::tempdir().expect("temp dir");
        let cfg = anthropic_oauth();
        let mut flow = LoginFlow::start_pkce_with_config(dir.path(), cfg)
            .await
            .expect("start");
        let port = flow.callback_port().expect("port");
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("connect");
            let request = "GET /callback?code=c&state=WRONG HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
            stream.write_all(request.as_bytes()).await.expect("write");
            let mut buf = Vec::new();
            let _ = stream.read_to_end(&mut buf).await;
        });
        fast_timeout(&mut flow);
        let err = flow.wait_for_callback().await.expect_err("state mismatch");
        assert!(err.to_string().contains("state mismatch"), "{err}");
    }

    #[tokio::test]
    async fn pkce_callback_surfaces_provider_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut flow = LoginFlow::start_pkce_with_config(
            dir.path(),
            mock_config(&anthropic_oauth(), "http://127.0.0.1:9"),
        )
        .await
        .expect("start");
        fast_timeout(&mut flow);
        let port = flow.callback_port().expect("port");
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("connect");
            let request = "GET /callback?error=access_denied HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
            stream.write_all(request.as_bytes()).await.expect("write");
            let mut buf = Vec::new();
            let _ = stream.read_to_end(&mut buf).await;
        });
        fast_timeout(&mut flow);
        let err = flow.wait_for_callback().await.expect_err("denied");
        assert!(err.to_string().contains("access_denied"), "{err}");
    }

    #[tokio::test]
    async fn pkce_wait_times_out_when_nobody_calls_back() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut flow = LoginFlow::start_pkce_with_config(
            dir.path(),
            mock_config(&anthropic_oauth(), "http://127.0.0.1:9"),
        )
        .await
        .expect("start");
        flow.timeout = StdDuration::ZERO;
        let err = flow.wait_for_token().await.expect_err("timeout");
        assert_eq!(err.code(), "timeout");
        assert_eq!(flow.stage(), LoginStage::WaitingForCallback);
        assert_eq!(err.code(), "timeout");
    }

    #[tokio::test]
    async fn manual_code_fallback_validates_state_and_completes() {
        let server = MockHttp::start(vec![(
            200,
            json!({"access_token": "sk-ant-oat01-access-token-abcdefghijkl"}).to_string(),
        )]);
        let cfg = mock_config(&anthropic_oauth(), &server.base);
        let dir = tempfile::tempdir().expect("temp dir");
        let mut flow = LoginFlow::start_pkce_with_config(dir.path(), cfg)
            .await
            .expect("start");
        fast_timeout(&mut flow);
        let state = flow.state.clone();
        let pasted = format!("http://localhost:53692/callback?code=manual-code-789&state={state}");
        let parsed = flow.submit_manual_code(&pasted).expect("manual code");
        assert_eq!(parsed.code, "manual-code-789");
        let tokens = flow.exchange_code(&parsed.code).await.expect("exchange");
        assert_eq!(
            tokens.access_token,
            "sk-ant-oat01-access-token-abcdefghijkl"
        );
        assert_eq!(flow.stage(), LoginStage::Complete);

        // A wrong state is rejected before any network call.
        let err = flow
            .submit_manual_code("http://localhost/cb?code=abc&state=nope")
            .expect_err("state mismatch");
        assert!(err.to_string().contains("state mismatch"), "{err}");
    }

    #[tokio::test]
    async fn api_key_flow_validates_and_stores() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut flow = LoginFlow::start_api_key(
            dir.path(),
            "Anthropic",
            "  export ANTHROPIC_API_KEY=sk-ant-api03-abcdefghijkl1234  ",
        )
        .await
        .expect("api key flow");
        assert_eq!(flow.provider(), "anthropic");
        assert_eq!(flow.stage(), LoginStage::Complete);
        let tokens = flow.wait_for_token().await.expect("stored");
        assert_eq!(tokens.access_token, "sk-ant-api03-abcdefghijkl1234");
        let store = AuthStore::load_at(&dir.path().join("auth.json")).expect("load");
        assert_eq!(
            store.get_api_key("anthropic"),
            Some("sk-ant-api03-abcdefghijkl1234")
        );

        let err = LoginFlow::start_api_key(dir.path(), "openai", "   ")
            .await
            .expect_err("empty key");
        assert!(
            err.to_string().contains("no API key provided") || err.to_string().contains("empty"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn start_for_a_provider_without_oauth_is_an_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        let err = LoginFlow::start_pkce(dir.path(), "mistral")
            .await
            .expect_err("no oauth");
        assert!(err.to_string().contains("no OAuth configuration"), "{err}");
        let err = LoginFlow::start_device_code(dir.path(), "anthropic")
            .await
            .expect_err("wrong flow");
        assert!(err.to_string().contains("device-code"), "{err}");
        let err = LoginFlow::start_pkce(dir.path(), "github-copilot")
            .await
            .expect_err("wrong flow");
        assert!(err.to_string().contains("PKCE"), "{err}");
    }

    #[tokio::test]
    async fn logout_removes_a_stored_credential() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let dir = tempfile::tempdir().expect("temp dir");
        LoginFlow::start_api_key(dir.path(), "anthropic", "sk-ant-api03-abcdefghijkl1234")
            .await
            .expect("store");
        let removed = logout(dir.path(), "anthropic").await.expect("logout");
        assert!(removed);
        let store = AuthStore::load_at(&dir.path().join("auth.json")).expect("load");
        assert!(store.is_empty());
        // Idempotent: a second logout removes nothing and does not error.
        let removed = logout(dir.path(), "anthropic").await.expect("logout again");
        assert!(!removed);
        // Unknown provider / empty name.
        let err = logout(dir.path(), "  ").await.expect_err("empty provider");
        assert!(err.to_string().contains("must not be empty"), "{err}");
    }

    #[tokio::test]
    async fn status_listing_reports_configured_and_source() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let dir = tempfile::tempdir().expect("temp dir");
        LoginFlow::start_api_key(dir.path(), "anthropic", "sk-ant-api03-abcdefghijkl1234")
            .await
            .expect("store");
        let _env = EnvGuard::set("OPENAI_API_KEY", "sk-openai-env-key-000000000000");

        let catalog: Vec<String> = vec![
            "anthropic".to_string(),
            "openai".to_string(),
            "mistral".to_string(),
            "ANTHROPIC".to_string(),
        ];
        let statuses = list_provider_statuses_for_home(dir.path(), &catalog).await;
        // Deduplicated, order preserved.
        assert_eq!(statuses.len(), 3);
        assert_eq!(statuses[0].provider, "anthropic");
        assert!(statuses[0].configured);
        assert_eq!(statuses[0].source, "file_store");
        assert!(statuses[0].supports_oauth);
        assert_eq!(statuses[0].display_name, "Anthropic (Claude Pro/Max)");
        assert_eq!(statuses[0].env_var.as_deref(), Some("ANTHROPIC_API_KEY"));

        assert_eq!(statuses[1].provider, "openai");
        assert!(statuses[1].configured);
        assert_eq!(statuses[1].source, "environment");
        assert!(statuses[1].supports_oauth);

        assert_eq!(statuses[2].provider, "mistral");
        assert!(!statuses[2].configured);
        assert_eq!(statuses[2].source, "none");
        assert!(!statuses[2].supports_oauth);
    }

    #[tokio::test]
    async fn status_listing_never_leaks_the_secret() {
        let _guard = env_lock_async().await;
        let _clean = EnvGuard::clear_all();
        let dir = tempfile::tempdir().expect("temp dir");
        let secret = "sk-ant-api03-supersecretvalue123456";
        LoginFlow::start_api_key(dir.path(), "anthropic", secret)
            .await
            .expect("store");
        let statuses =
            list_provider_statuses_for_home(dir.path(), &["anthropic".to_string()]).await;
        let json = serde_json::to_string(&statuses.iter().map(|s| s.to_json()).collect::<Vec<_>>())
            .expect("json");
        assert!(!json.contains(secret), "{json}");
        assert!(!format!("{:?}", statuses[0]).contains(secret));
        assert!(!statuses[0].summary().contains(secret));
    }

    #[tokio::test]
    async fn login_flow_debug_and_prompt_never_leak_secrets() {
        let dir = tempfile::tempdir().expect("temp dir");
        let flow = LoginFlow::start_pkce(dir.path(), "anthropic")
            .await
            .expect("start");
        let debug = format!("{flow:?}");
        let verifier = flow.pkce.as_ref().expect("pkce").verifier.clone();
        assert!(!debug.contains(&verifier), "verifier leaked: {debug}");
        let prompt_debug = format!("{:?}", flow.prompt());
        assert!(!prompt_debug.contains(&verifier), "{prompt_debug}");
        // The prompt URL does carry the public code_challenge (that is by
        // design), but never the verifier.
        let url = flow.browser_url().expect("url");
        assert!(!url.contains(&verifier), "{url}");
    }

    #[tokio::test]
    async fn device_flow_prompt_never_leaks_the_device_code() {
        let server = MockHttp::start(vec![(
            200,
            json!({
                "device_code": "device-code-secret-value-1234567890",
                "user_code": "WDJB-MJHT",
                "verification_uri": "https://github.com/login/device",
                "expires_in": 900,
                "interval": 1
            })
            .to_string(),
        )]);
        let cfg = mock_config(&github_copilot_oauth(), &server.base);
        let dir = tempfile::tempdir().expect("temp dir");
        let flow = LoginFlow::start_device_code_with_config(dir.path(), cfg)
            .await
            .expect("device flow");
        let debug = format!("{flow:?}");
        assert!(
            !debug.contains("device-code-secret-value-1234567890"),
            "{debug}"
        );
        let prompt_debug = format!("{:?}", flow.prompt());
        assert!(
            !prompt_debug.contains("device-code-secret-value-1234567890"),
            "{prompt_debug}"
        );
        // The user code is not a secret and must be visible in the prompt.
        let (user_code, _uri) = flow.device_code().expect("device code");
        assert!(!user_code.is_empty());
        assert!(prompt_debug.contains(user_code), "{prompt_debug}");
    }

    #[tokio::test]
    async fn poll_device_once_reports_pending_then_succeeds() {
        let counter = Arc::new(AtomicUsize::new(0));
        let server = MockHttp::start(vec![
            (200, device_code_response().to_string()),
            (400, json!({"error": "authorization_pending"}).to_string()),
            (
                200,
                json!({"access_token": "gho_device_token_abcdefghijklmnop"}).to_string(),
            ),
        ]);
        let cfg = mock_config(&github_copilot_oauth(), &server.base);
        let dir = tempfile::tempdir().expect("temp dir");
        let mut flow = LoginFlow::start_device_code_with_config(dir.path(), cfg)
            .await
            .expect("device flow");
        let first = flow.poll_device_once().await.expect("first poll");
        assert!(first.is_none());
        counter.fetch_add(1, Ordering::SeqCst);
        let second = flow.poll_device_once().await.expect("second poll");
        assert_eq!(
            second.expect("token").access_token,
            "gho_device_token_abcdefghijklmnop"
        );
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn stage_labels_are_stable() {
        assert_eq!(LoginStage::Idle.as_str(), "idle");
        assert_eq!(
            LoginStage::WaitingForCallback.as_str(),
            "waiting_for_callback"
        );
        assert_eq!(
            LoginStage::WaitingForDeviceApproval.as_str(),
            "waiting_for_device_approval"
        );
        assert_eq!(LoginStage::Complete.to_string(), "complete");
        assert_eq!(LoginStage::Failed.as_str(), "failed");
    }

    #[test]
    fn prompt_debug_includes_the_browser_url() {
        let prompt = LoginPrompt::Browser {
            url: "https://claude.ai/oauth/authorize?x=1".to_string(),
            instructions: "go".to_string(),
        };
        let debug = format!("{prompt:?}");
        assert!(debug.contains("claude.ai"), "{debug}");
        let rendered = RenderCheck::render(&prompt);
        assert!(rendered.contains("claude.ai"), "{rendered}");
    }

    /// Small helper to assert that a prompt renders its URL through the
    /// Debug impl (the only public rendering surface).
    struct RenderCheck;

    impl RenderCheck {
        fn render(prompt: &LoginPrompt) -> String {
            format!("{prompt:?}")
        }
    }
}
