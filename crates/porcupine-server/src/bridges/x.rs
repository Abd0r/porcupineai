//! X / Twitter v2 adapter (post + recent search).
//!
//! - post: `POST {base}/2/tweets` with `Authorization: Bearer <token>` and
//!   JSON body `{"text": text}` -> `{"data": {"id": "..."}}`.
//! - search: `GET {base}/2/tweets/search/recent?query=...&max_results=N` with
//!   `Authorization: Bearer <token>` -> `{"data": [{"id","text"}]}`.
//!
//! X has no inbound polling surface here, so `poll()` returns an empty list and
//! the status detail says "post/search adapter". Default base: `https://api.x.com`.

use super::common::{
    base_url, detail, http_client, http_error_message, limit_option, redact, resolve_token,
};
use super::types::{Bridge, BridgeMessage, BridgeStatus};
use async_trait::async_trait;
use porcupine_core::{BridgeConfig, PorcupineError, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Mutex;

const DEFAULT_BASE: &str = "https://api.x.com";
/// Maximum tweet length accepted by the v2 create endpoint.
const MAX_TWEET_CHARS: usize = 280;

/// One recent search hit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct XPost {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

/// X v2 adapter.
pub struct XBridge {
    cfg: BridgeConfig,
    token: Option<String>,
    base: String,
    client: Result<reqwest::Client>,
    active: Mutex<bool>,
}

impl XBridge {
    pub fn new(cfg: &BridgeConfig) -> Self {
        let token = resolve_token(cfg);
        let base = base_url(cfg, DEFAULT_BASE);
        let active = cfg.enabled && token.is_some();
        let client = http_client();
        if let Err(err) = &client {
            tracing::warn!(bridge = "x", error = %err, "failed to build HTTP client");
        }
        Self {
            cfg: cfg.clone(),
            token,
            base,
            client,
            active: Mutex::new(active),
        }
    }

    fn configured(&self) -> bool {
        self.cfg.enabled && self.token.is_some()
    }

    fn token(&self) -> Result<&str> {
        self.token.as_deref().ok_or_else(|| {
            PorcupineError::Config(
                "x bridge: no bearer token (set bridges.x.token or bridges.x.token_env)"
                    .to_string(),
            )
        })
    }

    fn client(&self) -> Result<&reqwest::Client> {
        self.client
            .as_ref()
            .map_err(|e| PorcupineError::Network(format!("x bridge: {e}")))
    }

    fn secrets(&self) -> Vec<Option<&str>> {
        vec![self.token.as_deref()]
    }

    /// Post one tweet; returns the tweet id.
    pub async fn post_tweet(&self, text: &str) -> Result<String> {
        let token = self.token()?;
        let client = self.client()?;
        let chars = text.chars().count();
        if chars == 0 {
            return Err(PorcupineError::ToolArgs {
                tool: "x".to_string(),
                message: "tweet text is empty".to_string(),
            });
        }
        if chars > MAX_TWEET_CHARS {
            return Err(PorcupineError::ToolArgs {
                tool: "x".to_string(),
                message: format!("tweet is {chars} characters (max {MAX_TWEET_CHARS})"),
            });
        }
        let url = format!("{}/2/tweets", self.base);
        let resp = client
            .post(&url)
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({ "text": text }))
            .send()
            .await
            .map_err(|e| PorcupineError::Network(format!("x bridge: post to {url} failed: {e}")))?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(PorcupineError::Network(http_error_message(
                "x",
                status.as_u16(),
                &body,
                &self.secrets(),
            )));
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
        let id = parsed
            .get("data")
            .and_then(|d| d.get("id"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("tweet-{}", uuid::Uuid::new_v4().simple()));
        Ok(id)
    }

    /// Recent search (`GET /2/tweets/search/recent`).
    pub async fn search(&self, query: &str) -> Result<Vec<XPost>> {
        let token = self.token()?;
        let client = self.client()?;
        let query = query.trim();
        if query.is_empty() {
            return Err(PorcupineError::ToolArgs {
                tool: "x".to_string(),
                message: "search query is empty".to_string(),
            });
        }
        let max_results = limit_option(&self.cfg, 10);
        let url = format!(
            "{}/2/tweets/search/recent?query={}&max_results={max_results}",
            self.base,
            encode_component(query)
        );
        let resp = client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .map_err(|e| PorcupineError::Network(format!("x bridge: search failed: {e}")))?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(PorcupineError::Network(http_error_message(
                "x",
                status.as_u16(),
                &body,
                &self.secrets(),
            )));
        }
        let parsed: serde_json::Value = serde_json::from_str(&body)
            .map_err(|e| PorcupineError::Json(format!("x bridge: search: {e}")))?;
        let rows = parsed
            .get("data")
            .and_then(|d| d.as_array())
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let id = row
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            if id.is_empty() {
                continue;
            }
            out.push(XPost {
                id,
                text: row
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                author_id: row
                    .get("author_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                created_at: row
                    .get("created_at")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            });
        }
        Ok(out)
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

#[async_trait]
impl Bridge for XBridge {
    fn name(&self) -> &'static str {
        "x"
    }

    fn is_configured(&self) -> bool {
        self.configured()
    }

    fn status(&self) -> BridgeStatus {
        let configured = self.configured();
        let why = if configured {
            format!("post/search adapter at {}", self.base)
        } else if !self.cfg.enabled {
            "set bridges.x.enabled = true".to_string()
        } else {
            "missing bearer token (bridges.x.token or token_env)".to_string()
        };
        BridgeStatus {
            name: "x".to_string(),
            configured,
            active: *self.active.lock().unwrap_or_else(|e| e.into_inner()),
            detail: redact(&detail("x", configured, &why), &self.secrets()),
        }
    }

    /// `target` is ignored: X posts always go to the authenticated account.
    async fn send_message(&self, _target: &str, text: &str) -> Result<String> {
        self.post_tweet(text).await
    }

    /// X exposes no inbound polling surface for this adapter.
    async fn poll(&self) -> Result<Vec<BridgeMessage>> {
        Ok(Vec::new())
    }

    async fn shutdown(&self) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconfigured_without_token() {
        let cfg = BridgeConfig {
            enabled: true,
            ..BridgeConfig::default()
        };
        let bridge = XBridge::new(&cfg);
        assert!(!bridge.is_configured());
        assert!(bridge.status().detail.contains("token"));
    }

    #[test]
    fn status_mentions_post_search_and_hides_token() {
        let cfg = BridgeConfig {
            enabled: true,
            token: Some("x-bearer-token-value".to_string()),
            base_url: Some("http://127.0.0.1:9".to_string()),
            ..BridgeConfig::default()
        };
        let bridge = XBridge::new(&cfg);
        let status = bridge.status();
        assert!(status.configured);
        assert!(
            status.detail.contains("post/search adapter"),
            "{}",
            status.detail
        );
        assert!(!status.detail.contains("x-bearer-token-value"));
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains("x-bearer-token-value"));
    }

    #[tokio::test]
    async fn empty_tweet_is_rejected_before_any_request() {
        let cfg = BridgeConfig {
            enabled: true,
            token: Some("tok".to_string()),
            base_url: Some("http://127.0.0.1:1".to_string()),
            ..BridgeConfig::default()
        };
        let bridge = XBridge::new(&cfg);
        let err = bridge.send_message("", "").await.unwrap_err();
        assert!(err.to_string().contains("empty"), "{err}");
    }
}
