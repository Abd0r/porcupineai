//! Email bridge (HTTP transport, mock-testable).
//!
//! The Rust port talks to a small HTTP mail gateway instead of speaking IMAP
//! and SMTP directly, so every call is a plain REST request:
//!
//! - send: `POST {base}/email/send` with JSON body
//!   `{"to","from","subject","body"}` (plus `Authorization: Bearer <token>`
//!   when a token is configured) -> `{"id": "..."}` or `{"messageId": "..."}`.
//! - list: `GET {base}/email/list?since=<cursor>&limit=<n>` -> JSON array of
//!   `{id, from, subject, body, date}`.
//!
//! `from`/`to`/`subject`/`limit` come from `bridges.email.options`.

use super::common::{
    detail, ensure_allowed, http_client, http_error_message, limit_option, option, redact,
    resolve_token,
};
use super::types::{Bridge, BridgeMessage, BridgeStatus};
use async_trait::async_trait;
use porcupine_core::{BridgeConfig, PorcupineError, Result};
use serde::Deserialize;
use serde_json::json;
use std::sync::Mutex;

const SUBJECT_MAX_CHARS: usize = 60;

/// One message returned by the mail gateway.
#[derive(Debug, Clone, Deserialize)]
struct EmailRow {
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    date: Option<serde_json::Value>,
}

/// Email HTTP adapter.
pub struct EmailBridge {
    cfg: BridgeConfig,
    token: Option<String>,
    base: Option<String>,
    client: Result<reqwest::Client>,
    /// Cursor passed as `?since=` on the next poll (last seen id or date).
    last_cursor: Mutex<Option<String>>,
    active: Mutex<bool>,
}

impl EmailBridge {
    pub fn new(cfg: &BridgeConfig) -> Self {
        let token = resolve_token(cfg);
        let raw_base = cfg
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| option(cfg, "base_url"))
            .map(|s| s.trim_end_matches('/').to_string());
        let client = http_client();
        if let Err(err) = &client {
            tracing::warn!(bridge = "email", error = %err, "failed to build HTTP client");
        }
        Self {
            cfg: cfg.clone(),
            token,
            base: raw_base,
            client,
            last_cursor: Mutex::new(None),
            active: Mutex::new(cfg.enabled),
        }
    }

    fn configured(&self) -> bool {
        self.cfg.enabled && self.base.is_some()
    }

    fn base(&self) -> Result<&str> {
        self.base.as_deref().ok_or_else(|| {
            PorcupineError::Config(
                "email bridge: no base_url (set bridges.email.base_url to the mail gateway, \
                 e.g. http://127.0.0.1:8787)"
                    .to_string(),
            )
        })
    }

    fn client(&self) -> Result<&reqwest::Client> {
        self.client
            .as_ref()
            .map_err(|e| PorcupineError::Network(format!("email bridge: {e}")))
    }

    fn secrets(&self) -> Vec<Option<&str>> {
        vec![self.token.as_deref()]
    }

    /// Default `From:` address (`options["from"]`).
    pub fn from_addr(&self) -> Option<&str> {
        option(&self.cfg, "from")
    }

    /// Default recipient (`options["to"]`).
    pub fn default_to(&self) -> Option<&str> {
        option(&self.cfg, "to")
    }

    fn auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.token.as_deref() {
            Some(tok) => req.bearer_auth(tok),
            None => req,
        }
    }

    /// Send one message with an explicit subject.
    pub async fn send_email(&self, to: &str, subject: &str, body: &str) -> Result<String> {
        let base = self.base()?;
        ensure_allowed(&self.cfg, "email", to)?;
        let client = self.client()?;
        let url = format!("{base}/email/send");
        let from = self.from_addr().unwrap_or("porcupine@localhost");
        let payload = json!({
            "to": to,
            "from": from,
            "subject": subject,
            "body": body,
        });
        let resp = self
            .auth(client.post(&url))
            .json(&payload)
            .send()
            .await
            .map_err(|e| {
                PorcupineError::Network(format!("email bridge: send to {url} failed: {e}"))
            })?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(PorcupineError::Network(http_error_message(
                "email",
                status.as_u16(),
                &text,
                &self.secrets(),
            )));
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
        let id = parsed
            .get("id")
            .or_else(|| parsed.get("messageId"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("email-{}", uuid::Uuid::new_v4().simple()));
        Ok(id)
    }

    /// List recent messages (newest-first as returned by the gateway).
    pub async fn list_messages(&self, limit: Option<usize>) -> Result<Vec<BridgeMessage>> {
        let base = self.base()?;
        let client = self.client()?;
        let limit = limit
            .unwrap_or_else(|| limit_option(&self.cfg, 10))
            .clamp(1, 100);
        let since = self
            .last_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut url = format!("{base}/email/list?limit={limit}");
        if let Some(since) = &since {
            url.push_str(&format!("&since={}", encode_component(since)));
        }
        let resp = self.auth(client.get(&url)).send().await.map_err(|e| {
            PorcupineError::Network(format!("email bridge: list {url} failed: {e}"))
        })?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(PorcupineError::Network(http_error_message(
                "email",
                status.as_u16(),
                &text,
                &self.secrets(),
            )));
        }
        let rows: Vec<EmailRow> = serde_json::from_str(&text)
            .map_err(|e| PorcupineError::Json(format!("email bridge: list: {e}")))?;
        let mut out = Vec::with_capacity(rows.len());
        for (idx, row) in rows.into_iter().enumerate() {
            let id = value_to_string(row.id).unwrap_or_else(|| format!("email-row-{idx}"));
            let subject = row.subject.unwrap_or_default();
            let body = row.body.unwrap_or_default();
            let text = if subject.is_empty() {
                body
            } else if body.is_empty() {
                subject
            } else {
                format!("{subject}\n{body}")
            };
            let timestamp =
                value_to_string(row.date).and_then(|d| super::common::parse_msg_timestamp(&d));
            out.push(BridgeMessage {
                id,
                sender: row.from.unwrap_or_else(|| "unknown".to_string()),
                text,
                timestamp,
            });
        }
        if let Some(last) = out.last() {
            *self.last_cursor.lock().unwrap_or_else(|e| e.into_inner()) = Some(last.id.clone());
        }
        Ok(out)
    }
}

fn value_to_string(value: Option<serde_json::Value>) -> Option<String> {
    match value? {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn subject_from_text(text: &str) -> String {
    let first_line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Porcupine message");
    let cut: String = first_line.chars().take(SUBJECT_MAX_CHARS).collect();
    cut.trim().to_string()
}

#[async_trait]
impl Bridge for EmailBridge {
    fn name(&self) -> &'static str {
        "email"
    }

    fn is_configured(&self) -> bool {
        self.configured()
    }

    fn status(&self) -> BridgeStatus {
        let configured = self.configured();
        let why = if configured {
            format!(
                "gateway {} (from {} -> default to {})",
                self.base.as_deref().unwrap_or("?"),
                self.from_addr().unwrap_or("porcupine@localhost"),
                self.default_to().unwrap_or("unspecified")
            )
        } else if !self.cfg.enabled {
            "set bridges.email.enabled = true".to_string()
        } else {
            "missing base_url (bridges.email.base_url)".to_string()
        };
        BridgeStatus {
            name: "email".to_string(),
            configured,
            active: *self.active.lock().unwrap_or_else(|e| e.into_inner()),
            detail: redact(&detail("email", configured, &why), &self.secrets()),
        }
    }

    async fn send_message(&self, target: &str, text: &str) -> Result<String> {
        let to = if target.trim().is_empty() {
            self.default_to().map(str::to_string).ok_or_else(|| {
                PorcupineError::Config(
                    "email bridge: no recipient (pass a target or set bridges.email.options.to)"
                        .to_string(),
                )
            })?
        } else {
            target.to_string()
        };
        let subject = option(&self.cfg, "subject")
            .map(str::to_string)
            .unwrap_or_else(|| subject_from_text(text));
        self.send_email(&to, &subject, text).await
    }

    async fn poll(&self) -> Result<Vec<BridgeMessage>> {
        if !self.configured() {
            return Ok(Vec::new());
        }
        self.list_messages(None).await
    }

    async fn shutdown(&self) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
}

impl EmailBridge {
    /// Force the in-memory cursor (used when the caller wants a specific window).
    pub fn set_cursor(&self, cursor: Option<String>) {
        *self.last_cursor.lock().unwrap_or_else(|e| e.into_inner()) = cursor;
    }

    /// Current cursor value.
    pub fn cursor(&self) -> Option<String> {
        self.last_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_requires_base_url() {
        let cfg = BridgeConfig {
            enabled: true,
            ..BridgeConfig::default()
        };
        let bridge = EmailBridge::new(&cfg);
        assert!(!bridge.is_configured());
        assert!(bridge.status().detail.contains("base_url"));
    }

    #[test]
    fn subject_falls_back_to_first_line() {
        assert_eq!(subject_from_text("hello\nworld"), "hello");
        let long = "x".repeat(200);
        assert_eq!(subject_from_text(&long).chars().count(), 60);
    }

    #[test]
    fn percent_encoding_is_query_safe() {
        assert_eq!(encode_component("a b&c"), "a%20b%26c");
    }
}
