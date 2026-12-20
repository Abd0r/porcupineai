//! Telegram bridge (Bot API, long-polling disabled — `timeout=0`).
//!
//! - send:  `POST {base}/bot{token}/sendMessage` JSON `{"chat_id","text"}`
//! - poll:  `GET  {base}/bot{token}/getUpdates?offset={last_update_id+1}&timeout=0`
//!
//! The offset cursor is kept in memory: the manager advances it past each
//! successfully parsed update so a second poll never replays history.
//! Default base: `https://api.telegram.org`.

use super::common::{
    allowlist, base_url, detail, ensure_allowed, http_client, http_error_message, redact,
    resolve_token,
};
use super::types::{Bridge, BridgeMessage, BridgeStatus};
use async_trait::async_trait;
use porcupine_core::{BridgeConfig, PorcupineError, Result};
use serde::Deserialize;
use serde_json::json;
use std::sync::Mutex;

const DEFAULT_BASE: &str = "https://api.telegram.org";

/// Telegram Bot API adapter.
pub struct TelegramBridge {
    cfg: BridgeConfig,
    token: Option<String>,
    base: String,
    client: Result<reqwest::Client>,
    /// Next `offset` to send (last_update_id + 1); 0 = no cursor yet.
    offset: Mutex<i64>,
    active: Mutex<bool>,
}

#[derive(Debug, Deserialize)]
struct TgUser {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    first_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TgChat {
    #[serde(default)]
    id: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct TgMessage {
    #[serde(default)]
    message_id: Option<i64>,
    #[serde(default)]
    chat: Option<TgChat>,
    #[serde(default)]
    from: Option<TgUser>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    date: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct TgUpdate {
    update_id: i64,
    #[serde(default)]
    message: Option<TgMessage>,
}

#[derive(Debug, Deserialize)]
struct TgEnvelope<T> {
    ok: bool,
    #[serde(default)]
    result: Option<T>,
    #[serde(default)]
    description: Option<String>,
}

impl TelegramBridge {
    pub fn new(cfg: &BridgeConfig) -> Self {
        let token = resolve_token(cfg);
        let base = base_url(cfg, DEFAULT_BASE);
        let active = cfg.enabled && token.is_some();
        let client = http_client();
        if let Err(err) = &client {
            tracing::warn!(bridge = "telegram", error = %err, "failed to build HTTP client");
        }
        Self {
            cfg: cfg.clone(),
            token,
            base,
            client,
            offset: Mutex::new(0),
            active: Mutex::new(active),
        }
    }

    fn configured(&self) -> bool {
        self.cfg.enabled && self.token.is_some()
    }

    fn client(&self) -> Result<&reqwest::Client> {
        self.client
            .as_ref()
            .map_err(|e| PorcupineError::Network(format!("telegram bridge: {e}")))
    }

    fn token(&self) -> Result<&str> {
        self.token.as_deref().ok_or_else(|| {
            PorcupineError::Config(
                "telegram bridge: no bot token (set bridges.telegram.token or token_env)"
                    .to_string(),
            )
        })
    }

    fn secrets(&self) -> Vec<Option<&str>> {
        vec![self.token.as_deref()]
    }

    fn api(&self, method: &str) -> String {
        format!(
            "{}/bot{}/{}",
            self.base,
            self.token.as_deref().unwrap_or(""),
            method
        )
    }

    /// Current offset (next update id to request). Exposed for tests/status.
    pub fn offset(&self) -> i64 {
        *self.offset.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[async_trait]
impl Bridge for TelegramBridge {
    fn name(&self) -> &'static str {
        "telegram"
    }

    fn is_configured(&self) -> bool {
        self.configured()
    }

    fn status(&self) -> BridgeStatus {
        let configured = self.configured();
        let allowed = allowlist(&self.cfg);
        let why = if configured {
            format!(
                "Bot API at {} ({} chat(s) allowed: {})",
                self.base,
                allowed.len(),
                if allowed.is_empty() {
                    "none".to_string()
                } else {
                    allowed.join(", ")
                }
            )
        } else if !self.cfg.enabled {
            "set bridges.telegram.enabled = true".to_string()
        } else {
            "missing bot token (bridges.telegram.token or token_env)".to_string()
        };
        BridgeStatus {
            name: "telegram".to_string(),
            configured,
            active: *self.active.lock().unwrap_or_else(|e| e.into_inner()),
            detail: redact(&detail("telegram", configured, &why), &self.secrets()),
        }
    }

    async fn send_message(&self, target: &str, text: &str) -> Result<String> {
        self.token()?;
        ensure_allowed(&self.cfg, "telegram", target)?;
        let client = self.client()?;
        let url = self.api("sendMessage");
        let resp = client
            .post(&url)
            .json(&json!({ "chat_id": target, "text": text }))
            .send()
            .await
            .map_err(|e| {
                PorcupineError::Network(format!("telegram bridge: sendMessage failed: {e}"))
            })?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(PorcupineError::Network(http_error_message(
                "telegram",
                status.as_u16(),
                &body,
                &self.secrets(),
            )));
        }
        let env: TgEnvelope<serde_json::Value> = serde_json::from_str(&body)
            .map_err(|e| PorcupineError::Json(format!("telegram: {e}")))?;
        if !env.ok {
            return Err(PorcupineError::Network(format!(
                "telegram bridge: {}",
                redact(
                    env.description
                        .as_deref()
                        .unwrap_or("api returned ok=false"),
                    &self.secrets()
                )
            )));
        }
        let id = env
            .result
            .as_ref()
            .and_then(|r| r.get("message_id"))
            .and_then(|v| v.as_i64())
            .map(|v| v.to_string())
            .unwrap_or_else(|| format!("telegram-{}", uuid::Uuid::new_v4().simple()));
        Ok(id)
    }

    async fn poll(&self) -> Result<Vec<BridgeMessage>> {
        if !self.configured() {
            return Ok(Vec::new());
        }
        self.token()?;
        let client = self.client()?;
        let offset = self.offset();
        let url = format!("{}?offset={offset}&timeout=0", self.api("getUpdates"));
        let resp = client.get(&url).send().await.map_err(|e| {
            PorcupineError::Network(format!(
                "telegram bridge: getUpdates failed (offset {offset}): {e}"
            ))
        })?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(PorcupineError::Network(http_error_message(
                "telegram",
                status.as_u16(),
                &body,
                &self.secrets(),
            )));
        }
        let env: TgEnvelope<Vec<TgUpdate>> = serde_json::from_str(&body)
            .map_err(|e| PorcupineError::Json(format!("telegram bridge: getUpdates: {e}")))?;
        if !env.ok {
            return Err(PorcupineError::Network(format!(
                "telegram bridge: {}",
                redact(
                    env.description
                        .as_deref()
                        .unwrap_or("api returned ok=false"),
                    &self.secrets()
                )
            )));
        }
        let updates = env.result.unwrap_or_default();
        let mut out = Vec::new();
        let mut next_offset = offset;
        for update in updates {
            next_offset = next_offset.max(update.update_id + 1);
            let Some(message) = update.message else {
                continue;
            };
            let text = message.text.unwrap_or_default();
            if text.trim().is_empty() {
                continue;
            }
            let sender = message
                .from
                .as_ref()
                .and_then(|u| u.username.clone().or_else(|| u.first_name.clone()))
                .unwrap_or_else(|| "unknown".to_string());
            let chat_id = message
                .chat
                .as_ref()
                .and_then(|c| c.id)
                .map(|id| id.to_string())
                .unwrap_or_else(|| sender.clone());
            let timestamp = message
                .date
                .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0));
            let id = match message.message_id {
                Some(mid) => format!("{chat_id}:{mid}"),
                None => format!("upd:{}", update.update_id),
            };
            out.push(BridgeMessage {
                id,
                sender,
                text,
                timestamp,
            });
        }
        *self.offset.lock().unwrap_or_else(|e| e.into_inner()) = next_offset;
        Ok(out)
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
        let bridge = TelegramBridge::new(&cfg);
        assert!(!bridge.is_configured());
        assert_eq!(bridge.offset(), 0);
        assert!(bridge.status().detail.contains("token"));
    }

    #[test]
    fn status_never_leaks_token() {
        let cfg = BridgeConfig {
            enabled: true,
            token: Some("123456:SUPER-SECRET-TG-TOKEN".to_string()),
            allow: vec!["42".to_string()],
            ..BridgeConfig::default()
        };
        let bridge = TelegramBridge::new(&cfg);
        assert!(bridge.is_configured());
        let json = serde_json::to_string(&bridge.status()).unwrap();
        assert!(!json.contains("SUPER-SECRET-TG-TOKEN"), "{json}");
        assert!(json.contains("42"), "{json}");
    }
}
