//! Native MCP OAuth 2.1 Authorization (RFC 9728 + RFC 8414 + RFC 7591 + PKCE).
//!
//! Lets users sign in to any OAuth-enabled remote MCP server (Notion, Linear,
//! Sentry, Figma, Supabase, Cloudflare, Stripe, etc.) with a single browser
//! click (`/mcp auth <id>` or `/mcp enable <id>`)—no manual API keys or
//! hardcoded client IDs required.
//!
//! Tokens and dynamic client metadata are persisted atomically to
//! `$PORCUPINE_RS_HOME/mcp_oauth.json` with `0600` permissions on unix and
//! refreshed automatically when expired.

use chrono::{DateTime, Duration, Utc};
use porcupine_auth::generate_pkce;
use porcupine_core::{PorcupineError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const OAUTH_STORE_FILE: &str = "mcp_oauth.json";
const CALLBACK_TIMEOUT_SECS: u64 = 180;
const REFRESH_SKEW_SECS: i64 = 60;

/// Discovered OAuth 2.1 endpoints for an MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthMetadata {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: Option<String>,
}

/// Persisted OAuth token + client metadata for one MCP server.
#[derive(Clone, Serialize, Deserialize)]
pub struct McpOAuthRecord {
    pub server_id: String,
    pub mcp_url: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub token_endpoint: String,
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
}

impl std::fmt::Debug for McpOAuthRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpOAuthRecord")
            .field("server_id", &self.server_id)
            .field("mcp_url", &self.mcp_url)
            .field("client_id", &self.client_id)
            .field("access_token", &"<redacted>")
            .field("has_refresh", &self.refresh_token.is_some())
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl McpOAuthRecord {
    pub fn is_expired(&self) -> bool {
        match self.expires_at {
            Some(exp) => Utc::now() + Duration::seconds(REFRESH_SKEW_SECS) >= exp,
            None => false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct McpOAuthStoreFile {
    #[serde(default)]
    servers: BTreeMap<String, McpOAuthRecord>,
}

fn store_path(home_dir: &Path) -> PathBuf {
    home_dir.join(OAUTH_STORE_FILE)
}

fn load_store(home_dir: &Path) -> McpOAuthStoreFile {
    let path = store_path(home_dir);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return McpOAuthStoreFile::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_store(home_dir: &Path, store: &McpOAuthStoreFile) -> Result<()> {
    std::fs::create_dir_all(home_dir)
        .map_err(|e| PorcupineError::Io(format!("create {}: {e}", home_dir.display())))?;
    let path = store_path(home_dir);
    let tmp = home_dir.join(format!(".{OAUTH_STORE_FILE}.{}.tmp", uuid::Uuid::new_v4()));
    let body = serde_json::to_string_pretty(store)
        .map_err(|e| PorcupineError::Json(format!("serialize mcp oauth store: {e}")))?;
    std::fs::write(&tmp, body)
        .map_err(|e| PorcupineError::Io(format!("write {}: {e}", tmp.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &path)
        .map_err(|e| PorcupineError::Io(format!("rename {}: {e}", path.display())))?;
    Ok(())
}

/// True when a saved OAuth record exists for `server_id`.
pub fn has_mcp_oauth_token(home_dir: &Path, server_id: &str) -> bool {
    let key = server_id.trim().to_ascii_lowercase();
    load_store(home_dir).servers.contains_key(&key)
}

/// Remove a saved OAuth record for `server_id` (e.g. `/mcp logout <id>`).
pub fn remove_mcp_oauth_token(home_dir: &Path, server_id: &str) -> Result<bool> {
    let key = server_id.trim().to_ascii_lowercase();
    let mut store = load_store(home_dir);
    let removed = store.servers.remove(&key).is_some();
    if removed {
        save_store(home_dir, &store)?;
    }
    Ok(removed)
}

/// Load a saved OAuth access token for `server_id` (sync fast-path; does not
/// refresh). Prefer [`ensure_fresh_mcp_token`] in async startup/reload paths.
pub fn load_mcp_oauth_token(home_dir: &Path, server_id: &str) -> Option<String> {
    let key = server_id.trim().to_ascii_lowercase();
    load_store(home_dir)
        .servers
        .get(&key)
        .map(|r| r.access_token.clone())
        .filter(|t| !t.trim().is_empty())
}

/// Load a fresh access token for `server_id`, automatically refreshing via
/// `refresh_token` when expired and persisting the updated credential.
pub async fn ensure_fresh_mcp_token(home_dir: &Path, server_id: &str) -> Option<String> {
    let key = server_id.trim().to_ascii_lowercase();
    let rec = load_store(home_dir).servers.get(&key).cloned()?;
    if !rec.is_expired() {
        return Some(rec.access_token);
    }
    let refresh = rec.refresh_token.clone()?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .ok()?;
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh.as_str()),
        ("client_id", rec.client_id.as_str()),
    ];
    if let Some(secret) = rec.client_secret.as_deref().filter(|s| !s.trim().is_empty()) {
        form.push(("client_secret", secret));
    }
    let resp = client
        .post(&rec.token_endpoint)
        .form(&form)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        tracing::warn!(server = %server_id, status = %resp.status(), "mcp oauth refresh failed");
        return Some(rec.access_token);
    }
    let body: Value = resp.json().await.ok()?;
    let new_access = body.get("access_token").and_then(|v| v.as_str())?.to_string();
    let new_refresh = body
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or(rec.refresh_token);
    let expires_at = body
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .map(|s| Utc::now() + Duration::seconds(s.max(60)));
    let updated = McpOAuthRecord {
        access_token: new_access.clone(),
        refresh_token: new_refresh,
        expires_at,
        ..rec
    };
    let mut store = load_store(home_dir);
    store.servers.insert(key, updated);
    let _ = save_store(home_dir, &store);
    Some(new_access)
}

/// Extract origin (`scheme://host[:port]`) from a URL string.
fn url_origin(raw: &str) -> Result<String> {
    let parsed = reqwest::Url::parse(raw)
        .map_err(|e| PorcupineError::Config(format!("invalid MCP URL `{raw}`: {e}")))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| PorcupineError::Config(format!("MCP URL missing host: `{raw}`")))?;
    let mut origin = format!("{}://{host}", parsed.scheme());
    if let Some(port) = parsed.port() {
        origin.push_str(&format!(":{port}"));
    }
    Ok(origin)
}

/// Discover OAuth 2.1 authorization server metadata for `mcp_url` per RFC 9728
/// (Protected Resource Metadata) and RFC 8414 (Authorization Server Metadata).
pub async fn discover_oauth_metadata(
    client: &reqwest::Client,
    mcp_url: &str,
) -> Result<OAuthMetadata> {
    let origin = url_origin(mcp_url)?;
    let prm_url = format!("{origin}/.well-known/oauth-protected-resource");
    let auth_server = match client.get(&prm_url).send().await {
        Ok(resp) if resp.status().is_success() => resp
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| {
                v.get("authorization_servers")
                    .and_then(|a| a.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|s| s.as_str())
                    .map(|s| s.trim_end_matches('/').to_string())
            })
            .unwrap_or_else(|| origin.clone()),
        _ => origin.clone(),
    };

    let as_url = format!("{auth_server}/.well-known/oauth-authorization-server");
    let resp = client.get(&as_url).send().await.map_err(|e| {
        PorcupineError::Network(format!("mcp oauth discovery failed at {as_url}: {e}"))
    })?;
    if !resp.status().is_success() {
        return Err(PorcupineError::Auth(format!(
            "MCP server at {mcp_url} does not expose OAuth metadata ({as_url} returned {})",
            resp.status()
        )));
    }
    let meta: Value = resp
        .json()
        .await
        .map_err(|e| PorcupineError::Json(format!("invalid OAuth metadata at {as_url}: {e}")))?;
    let authorization_endpoint = meta
        .get("authorization_endpoint")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| PorcupineError::Auth("OAuth metadata missing authorization_endpoint".into()))?;
    let token_endpoint = meta
        .get("token_endpoint")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| PorcupineError::Auth("OAuth metadata missing token_endpoint".into()))?;
    let registration_endpoint = meta
        .get("registration_endpoint")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Ok(OAuthMetadata {
        authorization_endpoint,
        token_endpoint,
        registration_endpoint,
    })
}

/// Register a public PKCE client via RFC 7591 Dynamic Client Registration.
pub async fn register_dynamic_client(
    client: &reqwest::Client,
    registration_endpoint: &str,
    redirect_uri: &str,
) -> Result<String> {
    let payload = json!({
        "client_name": "Porcupine",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none"
    });
    let resp = client
        .post(registration_endpoint)
        .json(&payload)
        .send()
        .await
        .map_err(|e| PorcupineError::Network(format!("dynamic client registration failed: {e}")))?;
    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .map_err(|e| PorcupineError::Json(format!("invalid DCR response: {e}")))?;
    if !status.is_success() {
        return Err(PorcupineError::Auth(format!(
            "dynamic client registration rejected ({status}): {body}"
        )));
    }
    body.get("client_id")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| PorcupineError::Auth("DCR response missing client_id".into()))
}

/// Run the full interactive OAuth 2.1 + PKCE + DCR browser sign-in flow for an
/// HTTP MCP server, saving the resulting tokens to `$PORCUPINE_RS_HOME/mcp_oauth.json`.
pub async fn run_mcp_oauth_flow<F>(
    home_dir: &Path,
    server_id: &str,
    mcp_url: &str,
    on_authorize_url: F,
) -> Result<McpOAuthRecord>
where
    F: FnOnce(&str),
{
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|e| PorcupineError::Network(format!("http client: {e}")))?;

    let meta = discover_oauth_metadata(&client, mcp_url).await?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| PorcupineError::Network(format!("bind oauth callback port: {e}")))?;
    let port = listener
        .local_addr()
        .map_err(|e| PorcupineError::Network(format!("callback local_addr: {e}")))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");

    let client_id = match meta.registration_endpoint.as_deref() {
        Some(reg) => register_dynamic_client(&client, reg, &redirect_uri).await?,
        None => "porcupine-cli".to_string(),
    };

    let pkce = generate_pkce();
    let state = uuid::Uuid::new_v4().simple().to_string();

    let mut auth_url = reqwest::Url::parse(&meta.authorization_endpoint)
        .map_err(|e| PorcupineError::Config(format!("invalid authorization_endpoint: {e}")))?;
    auth_url
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state);

    let url_str = auth_url.to_string();
    on_authorize_url(&url_str);
    open_browser(&url_str);

    // Wait for the browser redirect on localhost.
    let code = tokio::time::timeout(
        std::time::Duration::from_secs(CALLBACK_TIMEOUT_SECS),
        accept_oauth_callback(&listener, &state),
    )
    .await
    .map_err(|_| PorcupineError::Timeout("timed out waiting for OAuth browser callback".into()))??;

    // Exchange authorization code + PKCE verifier for tokens.
    let token_resp = client
        .post(&meta.token_endpoint)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("client_id", client_id.as_str()),
            ("code_verifier", pkce.verifier.as_str()),
        ])
        .send()
        .await
        .map_err(|e| PorcupineError::Network(format!("oauth token exchange failed: {e}")))?;
    let status = token_resp.status();
    let body: Value = token_resp
        .json()
        .await
        .map_err(|e| PorcupineError::Json(format!("invalid token response: {e}")))?;
    if !status.is_success() {
        return Err(PorcupineError::Auth(format!(
            "OAuth token exchange failed ({status}): {body}"
        )));
    }
    let access_token = body
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| PorcupineError::Auth("token response missing access_token".into()))?;
    let refresh_token = body
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let expires_at = body
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .map(|s| Utc::now() + Duration::seconds(s.max(60)));

    let key = server_id.trim().to_ascii_lowercase();
    let record = McpOAuthRecord {
        server_id: key.clone(),
        mcp_url: mcp_url.to_string(),
        client_id,
        client_secret: None,
        token_endpoint: meta.token_endpoint,
        access_token,
        refresh_token,
        expires_at,
    };
    let mut store = load_store(home_dir);
    store.servers.insert(key, record.clone());
    save_store(home_dir, &store)?;
    Ok(record)
}

async fn accept_oauth_callback(listener: &TcpListener, expected_state: &str) -> Result<String> {
    loop {
        let (mut stream, _) = listener
            .accept()
            .await
            .map_err(|e| PorcupineError::Network(format!("oauth callback accept: {e}")))?;
        let mut buf = [0u8; 4096];
        let n = match stream.read(&mut buf).await {
            Ok(0) => continue, // browser speculative preconnect
            Ok(n) => n,
            Err(_) => continue,
        };
        let req = String::from_utf8_lossy(&buf[..n]);
        let first_line = req.lines().next().unwrap_or("");
        let path = first_line.split_whitespace().nth(1).unwrap_or("/");
        if path.starts_with("/favicon") {
            let _ = stream
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            let _ = stream.shutdown().await;
            continue;
        }
        let parsed = reqwest::Url::parse(&format!("http://127.0.0.1{path}"))
            .map_err(|e| PorcupineError::Auth(format!("malformed callback URL: {e}")))?;

        let mut code = None;
        let mut state = None;
        let mut err = None;
        for (k, v) in parsed.query_pairs() {
            match k.as_ref() {
                "code" => code = Some(v.into_owned()),
                "state" => state = Some(v.into_owned()),
                "error" => err = Some(v.into_owned()),
                _ => {}
            }
        }

        let ok = err.is_none() && code.is_some() && state.as_deref() == Some(expected_state);
        let html = if ok {
            "<!doctype html><html><body style=\"font-family:-apple-system,sans-serif;background:#0b0c0f;color:#e5e7eb;display:flex;align-items:center;justify-content:center;height:100vh;margin:0\"><div style=\"text-align:center\"><h2 style=\"color:#10b981\">Porcupine Connected</h2><p>OAuth sign-in succeeded. You can close this tab and return to your terminal.</p></div></body></html>"
        } else {
            "<!doctype html><html><body style=\"font-family:-apple-system,sans-serif;background:#0b0c0f;color:#e5e7eb;display:flex;align-items:center;justify-content:center;height:100vh;margin:0\"><div style=\"text-align:center\"><h2 style=\"color:#ef4444\">Sign-in Cancelled</h2><p>Please return to Porcupine and try again.</p></div></body></html>"
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
            html.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;

        if let Some(e) = err {
            return Err(PorcupineError::Auth(format!("OAuth error: {e}")));
        }
        if state.as_deref() != Some(expected_state) {
            return Err(PorcupineError::Auth("OAuth state mismatch".into()));
        }
        return code.ok_or_else(|| PorcupineError::Auth("OAuth callback missing code".into()));
    }
}

/// Google OAuth 2.0 client credentials loaded from `GOOGLE_CLIENT_ID` /
/// `GOOGLE_CLIENT_SECRET` or `$PORCUPINE_RS_HOME/google_oauth_client.json`.
#[derive(Debug, Clone)]
pub struct GoogleOAuthClientConfig {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub credentials_file: PathBuf,
}

pub const GOOGLE_CLIENT_FILE: &str = "google_oauth_client.json";
pub const GOOGLE_TOKENS_FILE: &str = "google_oauth_tokens.json";
const GOOGLE_AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";

/// Scopes for each Google MCP connector (`google` authorizes all three at once).
pub fn google_scopes_for(server_id: &str) -> Option<&'static str> {
    match server_id.trim().to_ascii_lowercase().as_str() {
        "gmail" => Some("https://www.googleapis.com/auth/gmail.modify"),
        "google-calendar" => Some("https://www.googleapis.com/auth/calendar"),
        "google-drive" => Some("https://www.googleapis.com/auth/drive.readonly"),
        "google" => Some(
            "https://www.googleapis.com/auth/gmail.modify \
             https://www.googleapis.com/auth/calendar \
             https://www.googleapis.com/auth/drive.readonly",
        ),
        _ => None,
    }
}

/// True when `server_id` is one of the Google OAuth connectors.
pub fn is_google_mcp(server_id: &str) -> bool {
    google_scopes_for(server_id).is_some()
}

/// Import a downloaded Google Cloud Desktop OAuth `credentials.json` file into
/// `$PORCUPINE_RS_HOME/google_oauth_client.json` with `0600` permissions.
pub fn import_google_client_file(home_dir: &Path, src: &Path) -> Result<PathBuf> {
    let raw = std::fs::read_to_string(src).map_err(|e| {
        PorcupineError::Io(format!("read Google OAuth file {}: {e}", src.display()))
    })?;
    // Validate JSON contains a client_id before copying.
    let parsed: Value = serde_json::from_str(&raw).map_err(|e| {
        PorcupineError::Json(format!("invalid Google OAuth JSON {}: {e}", src.display()))
    })?;
    if extract_google_client_pair(&parsed).is_none() {
        return Err(PorcupineError::Config(
            "Google OAuth JSON must contain `installed.client_id`, `web.client_id`, or `client_id`"
                .to_string(),
        ));
    }
    std::fs::create_dir_all(home_dir)
        .map_err(|e| PorcupineError::Io(format!("create {}: {e}", home_dir.display())))?;
    let dest = home_dir.join(GOOGLE_CLIENT_FILE);
    std::fs::write(&dest, raw)
        .map_err(|e| PorcupineError::Io(format!("write {}: {e}", dest.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o600));
    }
    Ok(dest)
}

fn extract_google_client_pair(v: &Value) -> Option<(String, Option<String>)> {
    let section = v.get("installed").or_else(|| v.get("web")).unwrap_or(v);
    let cid = section
        .get("client_id")
        .and_then(|s| s.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let secret = section
        .get("client_secret")
        .and_then(|s| s.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some((cid, secret))
}

/// Resolve Google OAuth client credentials from env vars or local JSON file.
pub fn resolve_google_client(home_dir: &Path) -> Option<GoogleOAuthClientConfig> {
    let default_file = home_dir.join(GOOGLE_CLIENT_FILE);
    if let Ok(cid) = std::env::var("GOOGLE_CLIENT_ID") {
        if !cid.trim().is_empty() {
            let secret = std::env::var("GOOGLE_CLIENT_SECRET")
                .ok()
                .filter(|s| !s.trim().is_empty());
            if !default_file.exists() {
                let _ = std::fs::create_dir_all(home_dir);
                let json = json!({
                    "installed": {
                        "client_id": cid.trim(),
                        "client_secret": secret.as_deref().unwrap_or(""),
                        "auth_uri": GOOGLE_AUTH_ENDPOINT,
                        "token_uri": GOOGLE_TOKEN_ENDPOINT,
                        "redirect_uris": ["http://127.0.0.1"]
                    }
                });
                let _ = std::fs::write(&default_file, serde_json::to_string_pretty(&json).unwrap_or_default());
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&default_file, std::fs::Permissions::from_mode(0o600));
                }
            }
            return Some(GoogleOAuthClientConfig {
                client_id: cid.trim().to_string(),
                client_secret: secret,
                credentials_file: default_file,
            });
        }
    }
    let candidates = [
        Some(default_file),
        std::env::var("GMAIL_CREDENTIALS_PATH").ok().map(PathBuf::from),
        std::env::var("GOOGLE_OAUTH_CREDENTIALS").ok().map(PathBuf::from),
        std::env::var("GDRIVE_CREDENTIALS_PATH").ok().map(PathBuf::from),
    ];
    for path in candidates.into_iter().flatten() {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                if let Some((client_id, client_secret)) = extract_google_client_pair(&parsed) {
                    return Some(GoogleOAuthClientConfig {
                        client_id,
                        client_secret,
                        credentials_file: path,
                    });
                }
            }
        }
    }
    None
}

/// Run native Google OAuth 2.0 + PKCE browser sign-in for `gmail`,
/// `google-calendar`, `google-drive`, or `google` (all three at once).
pub async fn run_google_oauth_flow<F>(
    home_dir: &Path,
    server_id: &str,
    on_authorize_url: F,
) -> Result<McpOAuthRecord>
where
    F: FnOnce(&str),
{
    let scope = google_scopes_for(server_id).ok_or_else(|| {
        PorcupineError::Config(format!("`{server_id}` is not a Google OAuth connector"))
    })?;
    let client_cfg = resolve_google_client(home_dir).ok_or_else(|| {
        PorcupineError::Auth(format!(
            "Google OAuth client not configured yet. Download a Desktop OAuth `credentials.json` \
             from Google Cloud Console (APIs & Services → Credentials) and run:\n  \
             /mcp auth {server_id} /path/to/credentials.json\n\
             (or set GOOGLE_CLIENT_ID and GOOGLE_CLIENT_SECRET in ~/.zshrc)"
        ))
    })?;

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|e| PorcupineError::Network(format!("http client: {e}")))?;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| PorcupineError::Network(format!("bind google oauth callback: {e}")))?;
    let port = listener
        .local_addr()
        .map_err(|e| PorcupineError::Network(format!("callback local_addr: {e}")))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");

    let pkce = generate_pkce();
    let state = uuid::Uuid::new_v4().simple().to_string();

    let mut auth_url = reqwest::Url::parse(GOOGLE_AUTH_ENDPOINT)
        .map_err(|e| PorcupineError::Config(format!("invalid google auth url: {e}")))?;
    auth_url
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &client_cfg.client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", scope)
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent")
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state);

    let url_str = auth_url.to_string();
    on_authorize_url(&url_str);
    open_browser(&url_str);

    let code = tokio::time::timeout(
        std::time::Duration::from_secs(CALLBACK_TIMEOUT_SECS),
        accept_oauth_callback(&listener, &state),
    )
    .await
    .map_err(|_| PorcupineError::Timeout("timed out waiting for Google OAuth callback".into()))??;

    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
        ("client_id", client_cfg.client_id.as_str()),
        ("code_verifier", pkce.verifier.as_str()),
    ];
    if let Some(secret) = client_cfg.client_secret.as_deref() {
        form.push(("client_secret", secret));
    }

    let token_resp = client
        .post(GOOGLE_TOKEN_ENDPOINT)
        .form(&form)
        .send()
        .await
        .map_err(|e| PorcupineError::Network(format!("google token exchange failed: {e}")))?;
    let status = token_resp.status();
    let body: Value = token_resp
        .json()
        .await
        .map_err(|e| PorcupineError::Json(format!("invalid google token response: {e}")))?;
    if !status.is_success() {
        return Err(PorcupineError::Auth(format!(
            "Google OAuth token exchange failed ({status}): {body}"
        )));
    }
    let access_token = body
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| PorcupineError::Auth("google token response missing access_token".into()))?;
    let refresh_token = body
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let expires_at = body
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .map(|s| Utc::now() + Duration::seconds(s.max(60)));

    // Write standard Google tokens JSON (`0600`) for Google stdio MCP servers.
    let tokens_path = home_dir.join(GOOGLE_TOKENS_FILE);
    let google_tokens_json = json!({
        "access_token": access_token,
        "refresh_token": refresh_token,
        "token_type": "Bearer",
        "scope": scope,
        "expiry_date": expires_at.map(|e| e.timestamp_millis()),
    });
    let _ = std::fs::write(
        &tokens_path,
        serde_json::to_string_pretty(&google_tokens_json).unwrap_or_default(),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tokens_path, std::fs::Permissions::from_mode(0o600));
    }

    let targets: &[&str] = if server_id.eq_ignore_ascii_case("google") {
        &["gmail", "google-calendar", "google-drive"]
    } else {
        &[server_id]
    };
    let mut store = load_store(home_dir);
    let mut last_record = None;
    for target in targets {
        let key = target.trim().to_ascii_lowercase();
        let rec = McpOAuthRecord {
            server_id: key.clone(),
            mcp_url: GOOGLE_TOKEN_ENDPOINT.to_string(),
            client_id: client_cfg.client_id.clone(),
            client_secret: client_cfg.client_secret.clone(),
            token_endpoint: GOOGLE_TOKEN_ENDPOINT.to_string(),
            access_token: access_token.clone(),
            refresh_token: refresh_token.clone(),
            expires_at,
        };
        store.servers.insert(key, rec.clone());
        last_record = Some(rec);
    }
    save_store(home_dir, &store)?;
    Ok(last_record.unwrap())
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, routing::post, Json, Router};

    #[tokio::test]
    async fn full_mcp_oauth_discovery_dcr_pkce_and_refresh_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_prm = base.clone();
        let base_as = base.clone();

        let app = Router::new()
            .route(
                "/.well-known/oauth-protected-resource",
                get(move || {
                    let b = base_prm.clone();
                    async move { Json(json!({ "authorization_servers": [b] })) }
                }),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                get(move || {
                    let b = base_as.clone();
                    async move {
                        Json(json!({
                            "authorization_endpoint": format!("{b}/authorize"),
                            "token_endpoint": format!("{b}/token"),
                            "registration_endpoint": format!("{b}/register"),
                        }))
                    }
                }),
            )
            .route(
                "/register",
                post(|| async { Json(json!({ "client_id": "dyn-client-42" })) }),
            )
            .route(
                "/token",
                post(|body: String| async move {
                    if body.contains("grant_type=refresh_token") {
                        Json(json!({
                            "access_token": "tok-refreshed-2",
                            "refresh_token": "ref-2",
                            "expires_in": 3600
                        }))
                    } else {
                        Json(json!({
                            "access_token": "tok-initial-1",
                            "refresh_token": "ref-1",
                            "expires_in": 1
                        }))
                    }
                }),
            );

        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let mcp_url = format!("{base}/mcp");
        let client = reqwest::Client::new();
        let meta = discover_oauth_metadata(&client, &mcp_url).await.unwrap();
        assert_eq!(meta.token_endpoint, format!("{base}/token"));
        let cid = register_dynamic_client(
            &client,
            meta.registration_endpoint.as_deref().unwrap(),
            "http://127.0.0.1:9999/callback",
        )
        .await
        .unwrap();
        assert_eq!(cid, "dyn-client-42");

        // Persist an already-expired record and verify `ensure_fresh_mcp_token` refreshes it.
        let expired = McpOAuthRecord {
            server_id: "notion".to_string(),
            mcp_url,
            client_id: cid,
            client_secret: None,
            token_endpoint: meta.token_endpoint,
            access_token: "tok-initial-1".to_string(),
            refresh_token: Some("ref-1".to_string()),
            expires_at: Some(Utc::now() - Duration::seconds(10)),
        };
        let mut store = McpOAuthStoreFile::default();
        store.servers.insert("notion".to_string(), expired);
        save_store(tmp.path(), &store).unwrap();
        assert!(has_mcp_oauth_token(tmp.path(), "notion"));

        let fresh = ensure_fresh_mcp_token(tmp.path(), "notion").await.unwrap();
        assert_eq!(fresh, "tok-refreshed-2");
        assert_eq!(
            load_mcp_oauth_token(tmp.path(), "notion").as_deref(),
            Some("tok-refreshed-2")
        );

        assert!(remove_mcp_oauth_token(tmp.path(), "notion").unwrap());
        assert!(!has_mcp_oauth_token(tmp.path(), "notion"));
        srv.abort();
    }
}
