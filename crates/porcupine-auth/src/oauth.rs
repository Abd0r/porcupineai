//! OAuth 2.0 scaffolding: PKCE (S256), authorization-code exchange and the
//! device-authorization grant.
//!
//! Only the protocol mechanics live here — the caller owns the browser/device
//! UX. Nothing in this module logs a token or a code verifier, and every
//! `Debug` impl redacts secrets.

use crate::redact::redact_secret;
use base64::Engine as _;
use chrono::{DateTime, Duration, Utc};
use porcupine_core::{PorcupineError, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt;
use std::time::Duration as StdDuration;

/// How long a single token/device HTTP request may take.
const HTTP_TIMEOUT: StdDuration = StdDuration::from_secs(30);

/// Length in bytes of the generated PKCE verifier (RFC 7636 allows 32..=96).
const VERIFIER_BYTES: usize = 64;

/// Length in bytes of the random `state` parameter.
const STATE_BYTES: usize = 32;

/// How far *before* `expires_at` a stored OAuth token is considered stale.
///
/// A token is "within the skew window" when `now + EXPIRY_SKEW_SECONDS >=
/// expires_at`; [`crate::resolver::CredentialResolver::resolve`] refreshes it
/// proactively rather than racing the expiry on the next request.
pub const EXPIRY_SKEW_SECONDS: i64 = 60;

/// Percent-encode a query-string component (RFC 3986 unreserved set only).
fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            other => {
                use fmt::Write as _;
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}

/// Base64 engine used for PKCE: URL-safe alphabet, no padding (RFC 7636 §4.2).
fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// URL-safe base64 without padding.
pub fn base64_url_no_pad(bytes: &[u8]) -> String {
    b64url(bytes)
}

/// Lowercase hex encoding.
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// A PKCE verifier/challenge pair.
#[derive(Clone, PartialEq, Eq)]
pub struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

impl fmt::Debug for PkcePair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PkcePair")
            .field("verifier", &redact_secret(&self.verifier))
            .field("challenge", &self.challenge)
            .finish()
    }
}

/// Deterministic PKCE derivation: S256 challenge for `verifier`.
///
/// `challenge = BASE64URL-NOPAD(SHA256(ASCII(verifier)))`.
pub fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    b64url(&digest)
}

/// Generate a fresh verifier + S256 challenge using the OS RNG.
pub fn generate_pkce() -> PkcePair {
    let verifier = random_token(VERIFIER_BYTES);
    let challenge = pkce_challenge(&verifier);
    PkcePair {
        verifier,
        challenge,
    }
}

/// Build a [`PkcePair`] from a caller-supplied verifier (useful for tests and
/// for resuming a login whose verifier was stored elsewhere).
pub fn pkce_pair_from_verifier(verifier: &str) -> PkcePair {
    PkcePair {
        verifier: verifier.to_string(),
        challenge: pkce_challenge(verifier),
    }
}

/// Random URL-safe token of `bytes` bytes (base64url, no padding).
pub fn random_token(bytes: usize) -> String {
    use rand::RngCore;
    let mut buf = vec![0u8; bytes.max(1)];
    rand::thread_rng().fill_bytes(&mut buf);
    b64url(&buf)
}

/// Random `state` value for CSRF protection.
pub fn generate_state() -> String {
    random_token(STATE_BYTES)
}

/// An OAuth token set. `Debug` redacts both tokens.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default = "default_token_type")]
    pub token_type: String,
}

fn default_token_type() -> String {
    "Bearer".to_string()
}

impl fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenSet")
            .field("access_token", &redact_secret(&self.access_token))
            .field(
                "refresh_token",
                &self.refresh_token.as_deref().map(redact_secret),
            )
            .field("expires_at", &self.expires_at)
            .field("token_type", &self.token_type)
            .finish()
    }
}

impl TokenSet {
    /// Build a token set from a token-endpoint JSON body.
    ///
    /// `expires_in` (seconds) is converted to an absolute `expires_at` using
    /// `now`. Missing `token_type` defaults to `"Bearer"`.
    pub fn from_token_response(value: &Value, now: DateTime<Utc>) -> Result<Self> {
        let access_token = value
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                PorcupineError::Auth(
                    "oauth token response is missing a non-empty `access_token`".into(),
                )
            })?
            .to_string();

        let refresh_token = value
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let expires_at = value
            .get("expires_in")
            .and_then(Value::as_i64)
            .filter(|s| *s > 0)
            .map(|secs| now + Duration::seconds(secs));

        let token_type = value
            .get("token_type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Bearer")
            .to_string();

        Ok(TokenSet {
            access_token,
            refresh_token,
            expires_at,
            token_type,
        })
    }

    /// True when `expires_at` is in the past (or within `skew` of it).
    pub fn is_expired(&self, now: DateTime<Utc>, skew_secs: i64) -> bool {
        match self.expires_at {
            Some(at) => at <= now + Duration::seconds(skew_secs),
            None => false,
        }
    }

    /// True when this token should be refreshed before use.
    ///
    /// Uses the standard 60 second skew ([`EXPIRY_SKEW_SECONDS`]): a token
    /// whose `expires_at` is less than a minute away (or already past) is
    /// considered due for a refresh. A token without an expiry is never due.
    pub fn needs_refresh(&self, now: DateTime<Utc>) -> bool {
        self.is_expired(now, EXPIRY_SKEW_SECONDS)
    }

    /// True when the token is past its expiry and must not be used at all.
    ///
    /// Unlike [`Self::needs_refresh`] this ignores the skew window: an expired
    /// token is unusable even if a refresh is possible.
    pub fn is_actually_expired(&self, now: DateTime<Utc>) -> bool {
        match self.expires_at {
            Some(at) => at <= now,
            None => false,
        }
    }

    /// True when this token set can be refreshed (it carries a refresh token).
    pub fn can_refresh(&self) -> bool {
        self.refresh_token
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty())
    }

    /// `Authorization` header value (`"Bearer <token>"`).
    pub fn authorization_header(&self) -> String {
        format!("{} {}", self.token_type, self.access_token)
    }

    /// Redacted snapshot for logs/RPC.
    pub fn redacted(&self) -> Value {
        serde_json::json!({
            "access_token": redact_secret(&self.access_token),
            "refresh_token": self.refresh_token.as_deref().map(redact_secret),
            "expires_at": self.expires_at.map(|t| t.to_rfc3339()),
            "token_type": self.token_type,
        })
    }
}

/// RFC 8628 device-authorization response.
#[derive(Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_uri_complete: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<u64>,
}

impl fmt::Debug for DeviceCodeResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceCodeResponse")
            .field("device_code", &redact_secret(&self.device_code))
            .field("user_code", &self.user_code)
            .field("verification_uri", &self.verification_uri)
            .field("verification_uri_complete", &self.verification_uri_complete)
            .field("expires_in", &self.expires_in)
            .field("interval", &self.interval)
            .finish()
    }
}

impl DeviceCodeResponse {
    /// Parse a device-authorization endpoint response.
    ///
    /// Accepts the RFC 8628 field names (and GitHub's `verification_uri`
    /// spelling is the same; `verification_url` is accepted as an alias).
    pub fn from_json(value: &Value) -> Result<Self> {
        let required = |key: &str| -> Result<String> {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or_else(|| {
                    PorcupineError::Auth(format!(
                        "device code response is missing a non-empty `{key}`"
                    ))
                })
        };

        let device_code = required("device_code")?;
        let user_code = required("user_code")?;
        let verification_uri = match value.get("verification_uri").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => s.trim().to_string(),
            _ => required("verification_url")?,
        };
        let verification_uri_complete = value
            .get("verification_uri_complete")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        Ok(DeviceCodeResponse {
            device_code,
            user_code,
            verification_uri,
            verification_uri_complete,
            expires_in: value.get("expires_in").and_then(Value::as_u64),
            interval: value.get("interval").and_then(Value::as_u64),
        })
    }

    /// Suggested polling interval in seconds (defaults to 5 per RFC 8628,
    /// clamped to at least 1).
    pub fn poll_interval_secs(&self) -> u64 {
        self.interval.unwrap_or(5).max(1)
    }

    /// The URL a user should open, preferring the pre-filled variant.
    pub fn best_verification_uri(&self) -> &str {
        self.verification_uri_complete
            .as_deref()
            .unwrap_or(&self.verification_uri)
    }
}

/// Outcome of a device-token poll that did not produce a token yet.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DevicePollState {
    /// `authorization_pending` — keep polling at the current interval.
    Pending,
    /// `slow_down` — increase the interval by 5 seconds (RFC 8628 §3.5).
    SlowDown,
    /// Polling should stop: `access_denied`, `expired_token`, … (terminal).
    Denied,
}

/// Classify a device-token error response body.
pub fn classify_device_error(value: &Value) -> DevicePollState {
    match value
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "authorization_pending" => DevicePollState::Pending,
        "slow_down" => DevicePollState::SlowDown,
        _ => DevicePollState::Denied,
    }
}

/// OAuth client for one provider (authorization-code + device grant).
#[derive(Clone)]
pub struct OAuthClient {
    authorize_url: String,
    token_url: String,
    refresh_url: Option<String>,
    device_authorization_url: Option<String>,
    client_id: String,
    client_secret: Option<String>,
    scopes: Vec<String>,
    token_body_format: crate::providers::TokenBodyFormat,
    http: reqwest::Client,
}

impl fmt::Debug for OAuthClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthClient")
            .field("authorize_url", &self.authorize_url)
            .field("token_url", &self.token_url)
            .field("refresh_url", &self.refresh_url)
            .field("device_authorization_url", &self.device_authorization_url)
            .field("client_id", &redact_secret(&self.client_id))
            .field(
                "client_secret",
                &self.client_secret.as_deref().map(redact_secret),
            )
            .field("scopes", &self.scopes)
            .field("token_body_format", &self.token_body_format)
            .finish()
    }
}

impl OAuthClient {
    /// Create a client.
    ///
    /// The device-authorization endpoint defaults to the conventional
    /// `device_authorization_endpoint` derived from `authorize_url`; override it
    /// with [`OAuthClient::with_device_authorization_url`] when a provider uses
    /// a different path.
    pub fn new(authorize_url: &str, token_url: &str, client_id: &str, scopes: &[&str]) -> Self {
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .user_agent(format!("porcupine-rs/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        OAuthClient {
            authorize_url: authorize_url.to_string(),
            token_url: token_url.to_string(),
            refresh_url: None,
            device_authorization_url: None,
            client_id: client_id.to_string(),
            client_secret: None,
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            token_body_format: crate::providers::TokenBodyFormat::default(),
            http,
        }
    }

    /// Select the token-request body encoding.
    ///
    /// Providers that expect a JSON object (Anthropic's `/v1/oauth/token`) use
    /// [`crate::providers::TokenBodyFormat::Json`]; the default is
    /// `application/x-www-form-urlencoded` per RFC 6749.
    pub fn with_token_body_format(mut self, format: crate::providers::TokenBodyFormat) -> Self {
        self.token_body_format = format;
        self
    }

    /// Configured token-request body encoding.
    pub fn token_body_format(&self) -> crate::providers::TokenBodyFormat {
        self.token_body_format
    }

    /// Set a client secret for confidential clients.
    pub fn with_client_secret(mut self, secret: impl Into<String>) -> Self {
        self.client_secret = Some(secret.into());
        self
    }

    /// Override the device-authorization endpoint.
    pub fn with_device_authorization_url(mut self, url: impl Into<String>) -> Self {
        self.device_authorization_url = Some(url.into());
        self
    }

    /// Override the endpoint used for the `refresh_token` grant.
    ///
    /// Defaults to [`Self::token_url`], which is correct for every OAuth 2.0
    /// provider in the catalog.
    pub fn with_refresh_url(mut self, url: impl Into<String>) -> Self {
        self.refresh_url = Some(url.into());
        self
    }

    /// Endpoint used by [`Self::refresh_token`].
    pub fn refresh_endpoint(&self) -> &str {
        match self.refresh_url.as_deref() {
            Some(url) if !url.trim().is_empty() => url,
            _ => &self.token_url,
        }
    }

    /// Build a client for a catalog provider config.
    ///
    /// Honours `token_url`, the dedicated `refresh_url` (when present), the
    /// device-authorization endpoint and the token body encoding. A client
    /// secret is not part of a public provider config; attach one with
    /// [`Self::with_client_secret`] when a confidential client is used.
    pub fn for_provider(config: &crate::providers::OAuthProviderConfig) -> Self {
        let scopes: Vec<&str> = config.scopes.iter().map(String::as_str).collect();
        // Device-only providers have no authorize URL; the placeholder is never
        // used because those flows never build an authorize URL.
        let authorize = if config.authorize_url.is_empty() {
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

    /// Replace the scope list.
    pub fn with_scopes(mut self, scopes: &[&str]) -> Self {
        self.scopes = scopes.iter().map(|s| s.to_string()).collect();
        self
    }

    /// Configured authorization endpoint (no query parameters).
    pub fn authorize_endpoint(&self) -> &str {
        &self.authorize_url
    }

    pub fn token_url(&self) -> &str {
        &self.token_url
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    pub fn scopes(&self) -> &[String] {
        &self.scopes
    }

    /// Device-authorization endpoint used by [`Self::request_device_code`].
    pub fn device_authorization_url(&self) -> String {
        if let Some(url) = &self.device_authorization_url {
            return url.clone();
        }
        match url::Url::parse(&self.authorize_url) {
            Ok(mut u) => {
                u.set_path("/device_authorization");
                u.set_query(None);
                u.to_string()
            }
            Err(_) => self.authorize_url.clone(),
        }
    }

    /// Build the authorization-code URL with PKCE challenge and CSRF state.
    ///
    /// Contains `response_type=code`, `client_id`, `redirect_uri`,
    /// `scope` (space separated), `state`, `code_challenge`,
    /// `code_challenge_method=S256`.
    pub fn authorize_url(&self, redirect_uri: &str, pkce: &PkcePair, state: &str) -> String {
        let mut url = url::Url::parse(&self.authorize_url).unwrap_or_else(|_| {
            url::Url::parse("https://invalid.invalid/authorize").expect("static url")
        });
        {
            // Build the query string by hand: `query_pairs_mut` form-encodes a
            // space as `+`, while OAuth `scope` values are conventionally
            // percent-encoded (`read%20write`).
            let mut query = String::new();
            let mut push = |key: &str, value: &str| {
                if !query.is_empty() {
                    query.push('&');
                }
                query.push_str(&percent_encode_query(key));
                query.push('=');
                query.push_str(&percent_encode_query(value));
            };
            push("response_type", "code");
            push("client_id", &self.client_id);
            push("redirect_uri", redirect_uri);
            if !self.scopes.is_empty() {
                push("scope", &self.scopes.join(" "));
            }
            push("state", state);
            push("code_challenge", &pkce.challenge);
            push("code_challenge_method", "S256");
            // Preserve any query the configured authorize URL already carried.
            let existing = url.query().unwrap_or("").to_string();
            url.set_query(None);
            let combined = if existing.is_empty() {
                query
            } else {
                format!("{existing}&{query}")
            };
            url.set_query(Some(&combined));
        }
        url.to_string()
    }

    /// Exchange an authorization code for tokens using the PKCE verifier.
    pub async fn exchange_code(
        &self,
        code: &str,
        redirect_uri: &str,
        verifier: &str,
    ) -> Result<TokenSet> {
        if code.trim().is_empty() {
            return Err(PorcupineError::Auth(
                "authorization code must not be empty".into(),
            ));
        }
        if verifier.trim().is_empty() {
            return Err(PorcupineError::Auth(
                "PKCE verifier must not be empty".into(),
            ));
        }
        let mut form: Vec<(&str, String)> = vec![
            ("grant_type", "authorization_code".to_string()),
            ("code", code.to_string()),
            ("redirect_uri", redirect_uri.to_string()),
            ("client_id", self.client_id.clone()),
            ("code_verifier", verifier.to_string()),
        ];
        if let Some(secret) = &self.client_secret {
            form.push(("client_secret", secret.clone()));
        }
        let request = self
            .http
            .post(&self.token_url)
            .header(reqwest::header::ACCEPT, "application/json");
        let response = match self.token_body_format {
            crate::providers::TokenBodyFormat::Json => {
                // Anthropic's endpoint takes a JSON object
                // (`packages/ai/src/auth/oauth/anthropic.ts`).
                let mut object = serde_json::Map::new();
                for (key, value) in &form {
                    object.insert((*key).to_string(), Value::String(value.clone()));
                }
                request
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(Value::Object(object).to_string())
                    .send()
                    .await
            }
            crate::providers::TokenBodyFormat::FormUrlEncoded => request.form(&form).send().await,
        }
        .map_err(|e| self.network_error("token exchange", &e))?;
        self.parse_token_response(response, "token exchange").await
    }

    /// Exchange a refresh token for a fresh access token (RFC 6749 §6).
    ///
    /// The request mirrors the standard refresh grant — `grant_type=refresh_token`,
    /// `refresh_token`, `client_id` and (for confidential clients)
    /// `client_secret` — encoded according to the client's
    /// [`crate::providers::TokenBodyFormat`]: a JSON object with
    /// `Content-Type: application/json` for providers like Anthropic, and
    /// `application/x-www-form-urlencoded` otherwise.
    ///
    /// `previous` is the token set being refreshed (its `refresh_token` is what
    /// is sent). Providers that rotate refresh tokens return a new one; when
    /// the response omits `refresh_token`, the previous token is carried
    /// forward so the stored credential stays refreshable.
    pub async fn refresh_token(&self, previous: &TokenSet) -> Result<TokenSet> {
        let refresh_token = previous
            .refresh_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| {
                PorcupineError::Auth(
                    "cannot refresh: the stored credential has no refresh_token".into(),
                )
            })?;
        let mut form: Vec<(&str, String)> = vec![
            ("grant_type", "refresh_token".to_string()),
            ("refresh_token", refresh_token.to_string()),
            ("client_id", self.client_id.clone()),
        ];
        if let Some(secret) = &self.client_secret {
            form.push(("client_secret", secret.clone()));
        }
        let url = self.refresh_endpoint().to_string();
        let request = self
            .http
            .post(&url)
            .header(reqwest::header::ACCEPT, "application/json");
        let response = match self.token_body_format {
            crate::providers::TokenBodyFormat::Json => {
                // Anthropic's `/v1/oauth/token` takes a JSON object with
                // `Content-Type: application/json`.
                let mut object = serde_json::Map::new();
                for (key, value) in &form {
                    object.insert((*key).to_string(), Value::String(value.clone()));
                }
                request
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(Value::Object(object).to_string())
                    .send()
                    .await
            }
            crate::providers::TokenBodyFormat::FormUrlEncoded => request.form(&form).send().await,
        }
        .map_err(|e| self.network_error("token refresh", &e))?;
        let refreshed = self.parse_token_response(response, "token refresh").await?;
        Ok(TokenSet {
            refresh_token: refreshed
                .refresh_token
                .or_else(|| previous.refresh_token.clone()),
            ..refreshed
        })
    }

    /// Start the device-authorization grant.
    pub async fn request_device_code(&self, scope: &str) -> Result<DeviceCodeResponse> {
        let scope = if scope.trim().is_empty() {
            self.scopes.join(" ")
        } else {
            scope.to_string()
        };
        let mut form: Vec<(&str, String)> = vec![("client_id", self.client_id.clone())];
        if !scope.trim().is_empty() {
            form.push(("scope", scope));
        }
        if let Some(secret) = &self.client_secret {
            form.push(("client_secret", secret.clone()));
        }
        let url = self.device_authorization_url();
        let response = self
            .http
            .post(&url)
            .header(reqwest::header::ACCEPT, "application/json")
            .form(&form)
            .send()
            .await
            .map_err(|e| self.network_error("device authorization", &e))?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(PorcupineError::Auth(format!(
                "device authorization request failed with status {}",
                status.as_u16()
            )));
        }
        let json: Value = serde_json::from_str(&body).map_err(|e| {
            PorcupineError::Auth(format!("device authorization response was not JSON: {e}"))
        })?;
        DeviceCodeResponse::from_json(&json)
    }

    /// Issue a single device-token poll.
    ///
    /// Returns the [`crate::login_flow::DevicePollOutcome`] for callers that
    /// drive the polling loop themselves; [`Self::poll_device_token`] is the
    /// blocking wrapper used when no progress UI is needed.
    pub async fn poll_device_once(
        &self,
        device_code: &str,
    ) -> Result<crate::login_flow::DevicePollOutcome> {
        use crate::login_flow::DevicePollOutcome;
        if device_code.trim().is_empty() {
            return Err(PorcupineError::Auth("device code must not be empty".into()));
        }
        let mut form: Vec<(&str, String)> = vec![
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:device_code".to_string(),
            ),
            ("device_code", device_code.to_string()),
            ("client_id", self.client_id.clone()),
        ];
        if let Some(secret) = &self.client_secret {
            form.push(("client_secret", secret.clone()));
        }
        let response = self
            .http
            .post(&self.token_url)
            .header(reqwest::header::ACCEPT, "application/json")
            .form(&form)
            .send()
            .await
            .map_err(|e| self.network_error("device token poll", &e))?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let parsed: Option<Value> = serde_json::from_str(&body).ok();
        let has_oauth_error = parsed
            .as_ref()
            .and_then(|v| v.get("error").and_then(Value::as_str))
            .is_some();
        if status.is_success() && !has_oauth_error {
            let value = parsed.ok_or_else(|| {
                PorcupineError::Auth("device token response was not valid JSON".to_string())
            })?;
            let tokens = TokenSet::from_token_response(&value, Utc::now())?;
            return Ok(DevicePollOutcome::Authorized(Box::new(tokens)));
        }
        match parsed.as_ref().map(classify_device_error) {
            Some(DevicePollState::Pending) => Ok(DevicePollOutcome::Pending),
            Some(DevicePollState::SlowDown) => Ok(DevicePollOutcome::SlowDown),
            // `Denied`, or an unparseable error body: terminal.
            Some(DevicePollState::Denied) | None => {
                let detail = parsed
                    .as_ref()
                    .and_then(|v| v.get("error").and_then(Value::as_str))
                    .unwrap_or("unknown_error");
                let description = parsed
                    .as_ref()
                    .and_then(|v| v.get("error_description").and_then(Value::as_str))
                    .map(|d| format!(": {d}"))
                    .unwrap_or_default();
                Ok(DevicePollOutcome::Failed(format!(
                    "device authorization failed ({detail}){description}"
                )))
            }
        }
    }

    /// Poll the token endpoint until the user approves, the code expires, or
    /// `timeout_secs` elapses.
    ///
    /// Handles `authorization_pending` (keep polling), `slow_down` (add 5s to
    /// the interval, RFC 8628 §3.5) and terminal errors (`access_denied`,
    /// `expired_token`, …).
    pub async fn poll_device_token(
        &self,
        device_code: &str,
        interval_secs: u64,
        timeout_secs: u64,
    ) -> Result<TokenSet> {
        self.poll_device_token_with_interval(
            device_code,
            StdDuration::from_secs(interval_secs.max(1)),
            StdDuration::from_secs(timeout_secs.max(1)),
        )
        .await
    }

    /// [`Self::poll_device_token`] with sub-second polling and timeout control,
    /// for callers (and tests) that manage the cadence themselves.
    pub async fn poll_device_token_with_interval(
        &self,
        device_code: &str,
        interval: StdDuration,
        timeout: StdDuration,
    ) -> Result<TokenSet> {
        if device_code.trim().is_empty() {
            return Err(PorcupineError::Auth("device code must not be empty".into()));
        }
        let mut interval = interval;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(PorcupineError::Timeout(format!(
                    "device authorization was not approved within {}s",
                    timeout.as_secs()
                )));
            }
            let mut form: Vec<(&str, String)> = vec![
                (
                    "grant_type",
                    "urn:ietf:params:oauth:grant-type:device_code".to_string(),
                ),
                ("device_code", device_code.to_string()),
                ("client_id", self.client_id.clone()),
            ];
            if let Some(secret) = &self.client_secret {
                form.push(("client_secret", secret.clone()));
            }
            let response = self
                .http
                .post(&self.token_url)
                .header(reqwest::header::ACCEPT, "application/json")
                .form(&form)
                .send()
                .await
                .map_err(|e| self.network_error("device token poll", &e))?;

            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            let parsed: Option<Value> = serde_json::from_str(&body).ok();
            let has_oauth_error = parsed
                .as_ref()
                .and_then(|v| v.get("error").and_then(Value::as_str))
                .is_some();

            if status.is_success() && !has_oauth_error {
                let value = parsed.ok_or_else(|| {
                    PorcupineError::Auth("device token response was not valid JSON".to_string())
                })?;
                return TokenSet::from_token_response(&value, Utc::now());
            }

            let state = parsed
                .as_ref()
                .map(classify_device_error)
                .unwrap_or(DevicePollState::Denied);
            match state {
                DevicePollState::Pending => {}
                DevicePollState::SlowDown => {
                    interval = interval.saturating_add(StdDuration::from_secs(5))
                }
                DevicePollState::Denied => {
                    let detail = parsed
                        .as_ref()
                        .and_then(|v| v.get("error").and_then(Value::as_str))
                        .unwrap_or("unknown_error");
                    let description = parsed
                        .as_ref()
                        .and_then(|v| v.get("error_description").and_then(Value::as_str))
                        .map(|d| format!(": {d}"))
                        .unwrap_or_default();
                    return Err(PorcupineError::Auth(format!(
                        "device authorization failed ({detail}){description}"
                    )));
                }
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let sleep_for = interval.min(remaining);
            if sleep_for.is_zero() {
                return Err(PorcupineError::Timeout(
                    "device authorization was not approved in time".to_string(),
                ));
            }
            tokio::time::sleep(sleep_for).await;
        }
    }

    async fn parse_token_response(
        &self,
        response: reqwest::Response,
        context: &str,
    ) -> Result<TokenSet> {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            let detail = serde_json::from_str::<Value>(&body)
                .ok()
                .map(|v| {
                    let err = v.get("error").and_then(Value::as_str).unwrap_or("error");
                    let desc = v
                        .get("error_description")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if desc.is_empty() {
                        err.to_string()
                    } else {
                        format!("{err}: {desc}")
                    }
                })
                .unwrap_or_else(|| format!("status {}", status.as_u16()));
            return Err(PorcupineError::Auth(format!(
                "{context} failed ({}): {detail}",
                status.as_u16()
            )));
        }
        let value: Value = serde_json::from_str(&body)
            .map_err(|_| PorcupineError::Auth(format!("{context} response was not valid JSON")))?;
        TokenSet::from_token_response(&value, Utc::now())
    }

    /// Map a transport error to a `Network` error without leaking the URL's
    /// query string (which may carry a client secret for some providers).
    fn network_error(&self, context: &str, err: &reqwest::Error) -> PorcupineError {
        let kind = if err.is_timeout() {
            "timed out"
        } else if err.is_connect() {
            "could not connect"
        } else {
            "transport error"
        };
        PorcupineError::Network(format!("{context} request {kind}"))
    }
}

/// Build a hex PKCE verifier with a caller-provided seed (test helper that is
/// deterministic across platforms).
pub fn deterministic_verifier(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    hex(&digest[..32])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pkce_vector_rfc7636_style() {
        // Reference vector: a 43-char verifier and its independently computed
        // S256 challenge.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(pkce_challenge(verifier), expected);
        let pair = pkce_pair_from_verifier(verifier);
        assert_eq!(pair.verifier, verifier);
        assert_eq!(pair.challenge, expected);
    }

    #[test]
    fn pkce_challenge_is_sha256_base64url_no_pad() {
        let verifier = "porcupine-test-verifier-0123456789abcdefghijklmnop";
        let challenge = pkce_challenge(verifier);
        // 32 byte digest -> 43 base64url chars without padding.
        assert_eq!(challenge.len(), 43);
        assert!(!challenge.contains('='));
        assert!(!challenge.contains('+'));
        assert!(!challenge.contains('/'));
        // Independent recomputation.
        let manual = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        assert_eq!(challenge, manual);
    }

    #[test]
    fn generate_pkce_is_random_and_url_safe() {
        let a = generate_pkce();
        let b = generate_pkce();
        assert_ne!(a.verifier, b.verifier);
        assert_ne!(a.challenge, b.challenge);
        for pair in [&a, &b] {
            assert!(pair.verifier.len() >= 43 && pair.verifier.len() <= 128);
            assert!(pair
                .verifier
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
            assert_eq!(pair.challenge, pkce_challenge(&pair.verifier));
        }
    }

    #[test]
    fn pkce_pair_debug_redacts_verifier() {
        let pair = generate_pkce();
        let debug = format!("{pair:?}");
        assert!(!debug.contains(&pair.verifier), "verifier leaked: {debug}");
    }

    #[test]
    fn authorize_url_contains_required_params() {
        let client = OAuthClient::new(
            "https://auth.example.com/oauth/authorize",
            "https://auth.example.com/oauth/token",
            "porcupine-client",
            &["read", "write"],
        );
        let pkce = pkce_pair_from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        let url = client.authorize_url("http://127.0.0.1:1455/callback", &pkce, "state-abc123");
        let parsed = url::Url::parse(&url).expect("valid url");
        assert_eq!(parsed.host_str(), Some("auth.example.com"));
        assert_eq!(parsed.path(), "/oauth/authorize");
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
            Some("porcupine-client")
        );
        assert_eq!(
            params.get("redirect_uri").map(String::as_str),
            Some("http://127.0.0.1:1455/callback")
        );
        assert_eq!(params.get("scope").map(String::as_str), Some("read write"));
        assert_eq!(
            params.get("state").map(String::as_str),
            Some("state-abc123")
        );
        assert_eq!(
            params.get("code_challenge").map(String::as_str),
            Some("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM")
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert!(!url.contains('+'), "no form-encoded plus signs: {url}");
    }

    #[test]
    fn authorize_url_omits_empty_scope() {
        let client = OAuthClient::new(
            "https://auth.example.com/authorize",
            "https://auth.example.com/token",
            "cid",
            &[],
        );
        let pkce = pkce_pair_from_verifier("verifier-0123456789abcdefghijklmnopqrstuvwxyz");
        let url = client.authorize_url("https://app/cb", &pkce, "st");
        assert!(!url.contains("scope="), "{url}");
    }

    #[test]
    fn device_authorization_url_derives_from_authorize_url() {
        let client = OAuthClient::new(
            "https://auth.example.com/oauth/authorize?foo=bar",
            "https://auth.example.com/oauth/token",
            "cid",
            &["read"],
        );
        assert_eq!(
            client.device_authorization_url(),
            "https://auth.example.com/device_authorization"
        );
        let client = client.with_device_authorization_url("https://auth.example.com/device/code");
        assert_eq!(
            client.device_authorization_url(),
            "https://auth.example.com/device/code"
        );
    }

    #[test]
    fn device_code_response_parses_rfc8628_json() {
        let value = json!({
            "device_code": "GmRhmhcxhwAzkoEqiMEg_DnyEysNkuNhszIySk9eS",
            "user_code": "WDJB-MJHT",
            "verification_uri": "https://example.com/device",
            "verification_uri_complete": "https://example.com/device?user_code=WDJB-MJHT",
            "expires_in": 1800,
            "interval": 5
        });
        let parsed = DeviceCodeResponse::from_json(&value).expect("parse");
        assert_eq!(parsed.user_code, "WDJB-MJHT");
        assert_eq!(parsed.verification_uri, "https://example.com/device");
        assert_eq!(
            parsed.verification_uri_complete.as_deref(),
            Some("https://example.com/device?user_code=WDJB-MJHT")
        );
        assert_eq!(parsed.expires_in, Some(1800));
        assert_eq!(parsed.interval, Some(5));
        assert_eq!(parsed.poll_interval_secs(), 5);
        assert_eq!(
            parsed.best_verification_uri(),
            "https://example.com/device?user_code=WDJB-MJHT"
        );
    }

    #[test]
    fn device_code_response_defaults_and_alias() {
        let value = json!({
            "device_code": "device-code-value",
            "user_code": "ABCD-EFGH",
            "verification_url": "https://github.com/login/device"
        });
        let parsed = DeviceCodeResponse::from_json(&value).expect("parse");
        assert_eq!(parsed.verification_uri, "https://github.com/login/device");
        assert_eq!(parsed.verification_uri_complete, None);
        assert_eq!(parsed.poll_interval_secs(), 5);
        assert_eq!(
            parsed.best_verification_uri(),
            "https://github.com/login/device"
        );
        assert_eq!(parsed.expires_in, None);
    }

    #[test]
    fn device_code_response_missing_fields_is_an_error() {
        let err = DeviceCodeResponse::from_json(&json!({"user_code": "A"}))
            .expect_err("missing device_code");
        assert!(err.to_string().contains("device_code"));

        let err = DeviceCodeResponse::from_json(&json!({
            "device_code": "d", "user_code": "A"
        }))
        .expect_err("missing verification uri");
        assert!(err.to_string().contains("verification"));

        let err = DeviceCodeResponse::from_json(&json!({})).expect_err("empty");
        assert!(err.to_string().contains("device_code"));
    }

    #[test]
    fn device_code_debug_redacts_device_code() {
        let parsed = DeviceCodeResponse::from_json(&json!({
            "device_code": "GmRhmhcxhwAzkoEqiMEg_DnyEysNkuNhszIySk9eS",
            "user_code": "WDJB-MJHT",
            "verification_uri": "https://example.com/device"
        }))
        .expect("parse");
        let debug = format!("{parsed:?}");
        assert!(!debug.contains("GmRhmhcxhwAzkoEqiMEg_DnyEysNkuNhszIySk9eS"));
        assert!(debug.contains("WDJB-MJHT"), "user code is not secret");
    }

    #[test]
    fn device_error_classification() {
        assert_eq!(
            classify_device_error(&json!({"error": "authorization_pending"})),
            DevicePollState::Pending
        );
        assert_eq!(
            classify_device_error(&json!({"error": "slow_down"})),
            DevicePollState::SlowDown
        );
        assert_eq!(
            classify_device_error(&json!({"error": "access_denied"})),
            DevicePollState::Denied
        );
        assert_eq!(
            classify_device_error(&json!({"error": "expired_token"})),
            DevicePollState::Denied
        );
        assert_eq!(classify_device_error(&json!({})), DevicePollState::Denied);
    }

    #[test]
    fn token_set_parses_response_and_expiry() {
        let now = Utc::now();
        let value = json!({
            "access_token": "access-token-abcdefghijklmnop",
            "refresh_token": "refresh-token-abcdefghijklmnop",
            "expires_in": 3600,
            "token_type": "Bearer"
        });
        let set = TokenSet::from_token_response(&value, now).expect("token set");
        assert_eq!(set.access_token, "access-token-abcdefghijklmnop");
        assert_eq!(
            set.refresh_token.as_deref(),
            Some("refresh-token-abcdefghijklmnop")
        );
        assert_eq!(set.expires_at, Some(now + Duration::seconds(3600)));
        assert_eq!(set.token_type, "Bearer");
        assert!(!set.is_expired(now, 60));
        assert!(set.is_expired(now + Duration::seconds(3550), 60));
        assert_eq!(
            set.authorization_header(),
            "Bearer access-token-abcdefghijklmnop"
        );
    }

    #[test]
    fn token_set_defaults_token_type_and_handles_missing_expiry() {
        let now = Utc::now();
        let set = TokenSet::from_token_response(
            &json!({"access_token": "access-token-abcdefghijklmnop"}),
            now,
        )
        .expect("token set");
        assert_eq!(set.token_type, "Bearer");
        assert_eq!(set.expires_at, None);
        assert_eq!(set.refresh_token, None);
        // No expiry -> never considered expired.
        assert!(!set.is_expired(now + Duration::days(3650), 0));
    }

    #[test]
    fn token_set_rejects_missing_access_token() {
        let err = TokenSet::from_token_response(&json!({"token_type": "Bearer"}), Utc::now())
            .expect_err("missing access_token");
        assert!(err.to_string().contains("access_token"));
        let err = TokenSet::from_token_response(&json!({"access_token": "  "}), Utc::now())
            .expect_err("blank access_token");
        assert!(err.to_string().contains("access_token"));
    }

    #[test]
    fn token_set_debug_and_redacted_never_leak_tokens() {
        let set = TokenSet {
            access_token: "access-token-abcdefghijklmnop".to_string(),
            refresh_token: Some("refresh-token-abcdefghijklmnop".to_string()),
            expires_at: None,
            token_type: "Bearer".to_string(),
        };
        let debug = format!("{set:?}");
        assert!(!debug.contains("access-token-abcdefghijklmnop"), "{debug}");
        assert!(!debug.contains("refresh-token-abcdefghijklmnop"), "{debug}");
        assert!(debug.contains("acce…mnop"), "{debug}");

        let redacted = set.redacted().to_string();
        assert!(!redacted.contains("access-token-abcdefghijklmnop"));
        assert!(!redacted.contains("refresh-token-abcdefghijklmnop"));
    }

    #[test]
    fn token_set_serde_round_trip() {
        let set = TokenSet {
            access_token: "access-token-abcdefghijklmnop".to_string(),
            refresh_token: Some("refresh-token-abcdefghijklmnop".to_string()),
            expires_at: Some(Utc::now()),
            token_type: "Bearer".to_string(),
        };
        let json = serde_json::to_string(&set).expect("ser");
        let back: TokenSet = serde_json::from_str(&json).expect("de");
        assert_eq!(back.access_token, set.access_token);
        assert_eq!(back.refresh_token, set.refresh_token);
        assert_eq!(back.token_type, set.token_type);
    }

    #[test]
    fn oauth_client_debug_redacts_secrets() {
        let client = OAuthClient::new(
            "https://auth.example.com/authorize",
            "https://auth.example.com/token",
            "porcupine-client-id-123456",
            &["read"],
        )
        .with_client_secret("super-secret-client-secret-123456");
        let debug = format!("{client:?}");
        assert!(
            !debug.contains("super-secret-client-secret-123456"),
            "{debug}"
        );
        assert!(!debug.contains("porcupine-client-id-123456"), "{debug}");
    }

    #[tokio::test]
    async fn exchange_code_rejects_empty_inputs_before_network() {
        let client = OAuthClient::new("https://a/auth", "https://a/token", "cid", &["s"]);
        let err = client
            .exchange_code("", "https://cb", "verifier")
            .await
            .expect_err("empty code");
        assert!(err.to_string().contains("authorization code"));
        let err = client
            .exchange_code("code", "https://cb", "  ")
            .await
            .expect_err("empty verifier");
        assert!(err.to_string().contains("PKCE verifier"));
    }

    #[tokio::test]
    async fn poll_device_token_rejects_empty_device_code() {
        let client = OAuthClient::new("https://a/auth", "https://a/token", "cid", &["s"]);
        let err = client
            .poll_device_token("  ", 1, 2)
            .await
            .expect_err("empty device code");
        assert!(err.to_string().contains("device code"));
    }

    #[test]
    fn random_tokens_are_url_safe_and_unique() {
        let a = random_token(32);
        let b = random_token(32);
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
        assert!(a
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_ne!(generate_state(), generate_state());
    }

    /// Minimal one-shot HTTP server for exercising the OAuth HTTP paths without
    /// any live network. Returns (base_url, join_handle) and records the raw
    /// request bytes it received on the returned channel.
    fn spawn_mock_server(
        responses: Vec<(u16, String)>,
    ) -> (
        String,
        std::sync::mpsc::Receiver<String>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::Read;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            // Bound how long we wait for another connection: a client polls
            // more times than we have scripted responses, and an unbounded
            // `accept()` would hang the test thread (and `handle.join()`).
            let _ = listener.set_nonblocking(true);
            for (status, body) in responses {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break Some(stream),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            if std::time::Instant::now() >= deadline {
                                break None;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(_) => break None,
                    }
                };
                let Some(mut stream) = stream.take() else {
                    return;
                };
                let _ = stream.set_nonblocking(false);
                let stream = &mut stream;
                // Read headers, then the Content-Length body.
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                let mut header_end = None;
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if header_end.is_none() {
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    header_end = Some(pos + 4);
                                }
                            }
                            if let Some(end) = header_end {
                                let headers = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                                let content_len = headers
                                    .lines()
                                    .find_map(|l| {
                                        l.strip_prefix("content-length:")
                                            .and_then(|v| v.trim().parse::<usize>().ok())
                                    })
                                    .unwrap_or(0);
                                if buf.len() >= end + content_len {
                                    break;
                                }
                            }
                        }
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&buf).to_string());
                use std::io::Write as _;
                let response = format!(
                    "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), rx, handle)
    }

    #[tokio::test]
    async fn request_device_code_parses_server_response() {
        let (base, requests, handle) = spawn_mock_server(vec![(
            200,
            json!({
                "device_code": "device-code-from-server-1234",
                "user_code": "WDJB-MJHT",
                "verification_uri": "https://example.com/device",
                "verification_uri_complete": "https://example.com/device?user_code=WDJB-MJHT",
                "expires_in": 900,
                "interval": 5
            })
            .to_string(),
        )]);
        let client = OAuthClient::new(
            &format!("{base}/authorize"),
            &format!("{base}/token"),
            "porcupine-client",
            &["read", "write"],
        )
        .with_device_authorization_url(format!("{base}/device_authorization"));

        let resp = client.request_device_code("").await.expect("device code");
        assert_eq!(resp.user_code, "WDJB-MJHT");
        assert_eq!(resp.device_code, "device-code-from-server-1234");
        assert_eq!(resp.poll_interval_secs(), 5);

        let raw = requests.recv().expect("request");
        assert!(raw.starts_with("POST /device_authorization"), "{raw}");
        assert!(raw.contains("client_id=porcupine-client"), "{raw}");
        assert!(
            raw.contains("scope=read+write") || raw.contains("scope=read%20write"),
            "{raw}"
        );
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn request_device_code_reports_http_error() {
        let (base, _requests, handle) =
            spawn_mock_server(vec![(400, json!({"error": "invalid_client"}).to_string())]);
        let client = OAuthClient::new(
            &format!("{base}/authorize"),
            &format!("{base}/token"),
            "cid",
            &["read"],
        )
        .with_device_authorization_url(format!("{base}/device"));
        let err = client
            .request_device_code("read")
            .await
            .expect_err("http error");
        assert!(err.to_string().contains("400"), "{err}");
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn exchange_code_posts_pkce_verifier_and_parses_tokens() {
        let (base, requests, handle) = spawn_mock_server(vec![(
            200,
            json!({
                "access_token": "access-token-abcdefghijklmnop",
                "refresh_token": "refresh-token-abcdefghijklmnop",
                "expires_in": 3600,
                "token_type": "Bearer"
            })
            .to_string(),
        )]);
        let client = OAuthClient::new(
            &format!("{base}/authorize"),
            &format!("{base}/token"),
            "porcupine-client",
            &["read"],
        );

        let tokens = client
            .exchange_code(
                "auth-code-123",
                "http://127.0.0.1:1455/callback",
                "verifier-abc",
            )
            .await
            .expect("exchange");
        assert_eq!(tokens.access_token, "access-token-abcdefghijklmnop");
        assert_eq!(
            tokens.refresh_token.as_deref(),
            Some("refresh-token-abcdefghijklmnop")
        );
        assert!(tokens.expires_at.is_some());

        let raw = requests.recv().expect("request");
        assert!(raw.starts_with("POST /token"), "{raw}");
        assert!(raw.contains("grant_type=authorization_code"), "{raw}");
        assert!(raw.contains("code=auth-code-123"), "{raw}");
        assert!(raw.contains("code_verifier=verifier-abc"), "{raw}");
        assert!(
            raw.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fcallback"),
            "{raw}"
        );
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn exchange_code_sends_json_body_for_json_providers() {
        let (base, requests, handle) = spawn_mock_server(vec![(
            200,
            json!({
                "access_token": "access-token-abcdefghijklmnop",
                "refresh_token": "refresh-token-abcdefghijklmnop",
                "expires_in": 3600
            })
            .to_string(),
        )]);
        let client = OAuthClient::new(
            &format!("{base}/authorize"),
            &format!("{base}/v1/oauth/token"),
            "9d1c250a-e61b-44d9-88ed-5944d1962f5e",
            &["user:inference"],
        )
        .with_token_body_format(crate::providers::TokenBodyFormat::Json);
        assert_eq!(
            client.token_body_format(),
            crate::providers::TokenBodyFormat::Json
        );

        client
            .exchange_code(
                "auth-code-123",
                "http://localhost:53692/callback",
                "verifier-abc",
            )
            .await
            .expect("exchange");

        let raw = requests.recv().expect("request");
        assert!(raw.starts_with("POST /v1/oauth/token"), "{raw}");
        let lowered = raw.to_ascii_lowercase();
        assert!(lowered.contains("content-type: application/json"), "{raw}");
        let body = raw.split("\r\n\r\n").nth(1).unwrap_or("");
        let parsed: Value =
            serde_json::from_str(body).unwrap_or_else(|e| panic!("body must be JSON: {e}: {body}"));
        assert_eq!(parsed["grant_type"], "authorization_code");
        assert_eq!(parsed["code"], "auth-code-123");
        assert_eq!(parsed["redirect_uri"], "http://localhost:53692/callback");
        assert_eq!(parsed["code_verifier"], "verifier-abc");
        assert_eq!(parsed["client_id"], "9d1c250a-e61b-44d9-88ed-5944d1962f5e");
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn exchange_code_defaults_to_form_urlencoded() {
        let (base, requests, handle) = spawn_mock_server(vec![(
            200,
            json!({"access_token": "access-token-abcdefghijklmnop"}).to_string(),
        )]);
        let client = OAuthClient::new(
            &format!("{base}/authorize"),
            &format!("{base}/oauth/token"),
            "cid",
            &["read"],
        );
        assert_eq!(
            client.token_body_format(),
            crate::providers::TokenBodyFormat::FormUrlEncoded
        );
        client
            .exchange_code("auth-code-123", "https://cb", "verifier-abc")
            .await
            .expect("exchange");

        let raw = requests.recv().expect("request");
        let lowered = raw.to_ascii_lowercase();
        assert!(
            lowered.contains("content-type: application/x-www-form-urlencoded"),
            "{raw}"
        );
        assert!(raw.contains("grant_type=authorization_code"), "{raw}");
        assert!(raw.contains("code_verifier=verifier-abc"), "{raw}");
        let body = raw.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(
            serde_json::from_str::<Value>(body).is_err(),
            "form body must not be JSON: {body}"
        );
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn exchange_code_surfaces_oauth_error_description() {
        let (base, _requests, handle) = spawn_mock_server(vec![(
            400,
            json!({"error": "invalid_grant", "error_description": "code expired"}).to_string(),
        )]);
        let client = OAuthClient::new(
            &format!("{base}/authorize"),
            &format!("{base}/token"),
            "cid",
            &[],
        );
        let err = client
            .exchange_code("code", "https://cb", "verifier")
            .await
            .expect_err("error");
        let text = err.to_string();
        assert!(text.contains("invalid_grant"), "{text}");
        assert!(text.contains("code expired"), "{text}");
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn poll_device_token_handles_pending_then_success() {
        let (base, _requests, handle) = spawn_mock_server(vec![
            (400, json!({"error": "authorization_pending"}).to_string()),
            (
                200,
                json!({
                    "access_token": "access-token-abcdefghijklmnop",
                    "expires_in": 60
                })
                .to_string(),
            ),
        ]);
        let client = OAuthClient::new(
            &format!("{base}/authorize"),
            &format!("{base}/token"),
            "cid",
            &["read"],
        );
        let tokens = client
            .poll_device_token("device-code-123", 0, 10)
            .await
            .expect("token");
        assert_eq!(tokens.access_token, "access-token-abcdefghijklmnop");
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn poll_device_token_surfaces_terminal_denial() {
        let (base, _requests, handle) = spawn_mock_server(vec![(
            400,
            json!({"error": "access_denied", "error_description": "user denied"}).to_string(),
        )]);
        let client = OAuthClient::new(
            &format!("{base}/authorize"),
            &format!("{base}/token"),
            "cid",
            &["read"],
        );
        let err = client
            .poll_device_token("device-code-123", 0, 10)
            .await
            .expect_err("denied");
        let text = err.to_string();
        assert!(text.contains("access_denied"), "{text}");
        assert!(text.contains("user denied"), "{text}");
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn poll_device_token_times_out_on_persistent_pending() {
        let (base, _requests, handle) = spawn_mock_server(vec![
            (400, json!({"error": "authorization_pending"}).to_string()),
            (400, json!({"error": "authorization_pending"}).to_string()),
        ]);
        let client = OAuthClient::new(
            &format!("{base}/authorize"),
            &format!("{base}/token"),
            "cid",
            &["read"],
        );
        let err = client
            .poll_device_token("device-code-123", 1, 1)
            .await
            .expect_err("timeout");
        assert_eq!(err.code(), "timeout");
        handle.join().expect("server thread");
    }

    #[test]
    fn deterministic_verifier_helper_is_stable() {
        assert_eq!(
            deterministic_verifier("seed"),
            deterministic_verifier("seed")
        );
        assert_ne!(
            deterministic_verifier("seed"),
            deterministic_verifier("other")
        );
        assert_eq!(deterministic_verifier("seed").len(), 64);
    }

    // ------------------------------------------------------------------
    // refresh_token grant
    // ------------------------------------------------------------------

    /// A previously issued token set to hand to `refresh_token`.
    fn previous_tokens() -> TokenSet {
        TokenSet {
            access_token: "old-access-token-abcdefghijklmnop".to_string(),
            refresh_token: Some("old-refresh-token-abcdefghijklmnop".to_string()),
            expires_at: Some(Utc::now() - Duration::seconds(30)),
            token_type: "Bearer".to_string(),
        }
    }

    #[tokio::test]
    async fn refresh_token_posts_form_encoded_refresh_grant() {
        let (base, requests, handle) = spawn_mock_server(vec![(
            200,
            json!({
                "access_token": "fresh-access-token-abcdefghijklmnop",
                "refresh_token": "fresh-refresh-token-abcdefghijklmnop",
                "expires_in": 3600,
                "token_type": "Bearer"
            })
            .to_string(),
        )]);
        let client = OAuthClient::new(
            &format!("{base}/authorize"),
            &format!("{base}/oauth/token"),
            "porcupine-client",
            &["read"],
        );
        assert_eq!(
            client.token_body_format(),
            crate::providers::TokenBodyFormat::FormUrlEncoded
        );

        let refreshed = client
            .refresh_token(&previous_tokens())
            .await
            .expect("refresh");
        assert_eq!(
            refreshed.access_token,
            "fresh-access-token-abcdefghijklmnop"
        );
        assert_eq!(
            refreshed.refresh_token.as_deref(),
            Some("fresh-refresh-token-abcdefghijklmnop")
        );
        assert!(refreshed.expires_at.is_some());

        let raw = requests.recv().expect("request");
        assert!(raw.starts_with("POST /oauth/token"), "{raw}");
        let lowered = raw.to_ascii_lowercase();
        assert!(
            lowered.contains("content-type: application/x-www-form-urlencoded"),
            "{raw}"
        );
        assert!(raw.contains("grant_type=refresh_token"), "{raw}");
        assert!(
            raw.contains("refresh_token=old-refresh-token-abcdefghijklmnop"),
            "{raw}"
        );
        assert!(raw.contains("client_id=porcupine-client"), "{raw}");
        let body = raw.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(
            serde_json::from_str::<Value>(body).is_err(),
            "form body must not be JSON: {body}"
        );
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn refresh_token_sends_json_body_for_anthropic() {
        let (base, requests, handle) = spawn_mock_server(vec![(
            200,
            json!({
                "access_token": "sk-ant-oat01-fresh-access-token",
                "refresh_token": "sk-ant-ort01-fresh-refresh-token",
                "expires_in": 28800
            })
            .to_string(),
        )]);
        let client = OAuthClient::new(
            &format!("{base}/authorize"),
            &format!("{base}/v1/oauth/token"),
            crate::providers::ANTHROPIC_CLIENT_ID,
            &["user:inference"],
        )
        .with_token_body_format(crate::providers::TokenBodyFormat::Json);

        let refreshed = client
            .refresh_token(&previous_tokens())
            .await
            .expect("refresh");
        assert_eq!(refreshed.access_token, "sk-ant-oat01-fresh-access-token");

        let raw = requests.recv().expect("request");
        assert!(raw.starts_with("POST /v1/oauth/token"), "{raw}");
        let lowered = raw.to_ascii_lowercase();
        assert!(lowered.contains("content-type: application/json"), "{raw}");
        let body = raw.split("\r\n\r\n").nth(1).unwrap_or("");
        let parsed: Value =
            serde_json::from_str(body).unwrap_or_else(|e| panic!("body must be JSON: {e}: {body}"));
        assert_eq!(parsed["grant_type"], "refresh_token");
        assert_eq!(
            parsed["refresh_token"],
            "old-refresh-token-abcdefghijklmnop"
        );
        assert_eq!(parsed["client_id"], crate::providers::ANTHROPIC_CLIENT_ID);
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn refresh_token_keeps_the_previous_refresh_token_when_omitted() {
        let (base, _requests, handle) = spawn_mock_server(vec![(
            200,
            json!({"access_token": "fresh-access-token-abcdefghijklmnop"}).to_string(),
        )]);
        let client = OAuthClient::new(
            &format!("{base}/authorize"),
            &format!("{base}/token"),
            "cid",
            &[],
        );
        let previous = previous_tokens();
        let refreshed = client.refresh_token(&previous).await.expect("refresh");
        assert_eq!(
            refreshed.refresh_token.as_deref(),
            previous.refresh_token.as_deref(),
            "a non-rotating provider must not lose the refresh token"
        );
        assert_eq!(refreshed.expires_at, None);
        handle.join().expect("server thread");
    }

    #[tokio::test]
    async fn refresh_token_requires_a_refresh_token_before_any_network() {
        let client = OAuthClient::new("https://a/auth", "https://a/token", "cid", &["s"]);
        let mut tokens = previous_tokens();
        tokens.refresh_token = None;
        let err = client
            .refresh_token(&tokens)
            .await
            .expect_err("no refresh token");
        assert!(err.to_string().contains("no refresh_token"), "{err}");

        tokens.refresh_token = Some("   ".to_string());
        let err = client
            .refresh_token(&tokens)
            .await
            .expect_err("blank refresh token");
        assert!(err.to_string().contains("no refresh_token"), "{err}");
    }

    #[tokio::test]
    async fn refresh_token_surfaces_oauth_error_detail() {
        let (base, _requests, handle) = spawn_mock_server(vec![(
            400,
            json!({"error": "invalid_grant", "error_description": "refresh token revoked"})
                .to_string(),
        )]);
        let client = OAuthClient::new(
            &format!("{base}/authorize"),
            &format!("{base}/token"),
            "cid",
            &[],
        );
        let err = client
            .refresh_token(&previous_tokens())
            .await
            .expect_err("revoked");
        let text = err.to_string();
        assert!(text.contains("invalid_grant"), "{text}");
        assert!(text.contains("refresh token revoked"), "{text}");
        handle.join().expect("server thread");
    }

    #[test]
    fn refresh_endpoint_defaults_to_the_token_url() {
        let client = OAuthClient::new("https://a/auth", "https://a/token", "cid", &[]);
        assert_eq!(client.refresh_endpoint(), "https://a/token");
        let client = client.with_refresh_url("https://a/refresh");
        assert_eq!(client.refresh_endpoint(), "https://a/refresh");
        // A blank override falls back to the token URL.
        let client = client.with_refresh_url("   ");
        assert_eq!(client.refresh_endpoint(), "https://a/token");
    }

    #[test]
    fn expiry_skew_window_is_sixty_seconds() {
        let now = Utc::now();
        assert_eq!(EXPIRY_SKEW_SECONDS, 60);
        let mut tokens = TokenSet {
            access_token: "access-token-abcdefghijklmnop".to_string(),
            refresh_token: Some("refresh-token-abcdefghijklmnop".to_string()),
            expires_at: Some(now + Duration::seconds(60)),
            token_type: "Bearer".to_string(),
        };
        // Exactly at the skew boundary: due for a refresh.
        assert!(tokens.needs_refresh(now));
        assert!(!tokens.is_actually_expired(now));
        // One second past the skew boundary: still fresh, no refresh.
        tokens.expires_at = Some(now + Duration::seconds(61));
        assert!(!tokens.needs_refresh(now));
        // Already expired.
        tokens.expires_at = Some(now - Duration::seconds(1));
        assert!(tokens.needs_refresh(now));
        assert!(tokens.is_actually_expired(now));
        // No expiry -> never due, never expired.
        tokens.expires_at = None;
        assert!(!tokens.needs_refresh(now));
        assert!(!tokens.is_actually_expired(now));
        assert!(tokens.can_refresh());
    }

    #[test]
    fn for_provider_honours_urls_and_body_format() {
        let config = crate::providers::anthropic_oauth();
        let client = OAuthClient::for_provider(&config);
        assert_eq!(client.token_url(), config.token_url);
        assert_eq!(
            client.refresh_endpoint(),
            config.refresh_url.as_deref().unwrap_or(&config.token_url)
        );
        assert_eq!(client.client_id(), crate::providers::ANTHROPIC_CLIENT_ID);
        assert_eq!(
            client.token_body_format(),
            crate::providers::TokenBodyFormat::Json
        );

        let mut with_refresh = config.clone();
        with_refresh.refresh_url = Some("https://claude.ai/oauth/refresh".to_string());
        let client = OAuthClient::for_provider(&with_refresh);
        assert_eq!(client.refresh_endpoint(), "https://claude.ai/oauth/refresh");
    }
}
