//! Discord bridge: REST-only (no gateway websocket), bot token auth.
//!
//! - send: `POST {base}/api/v10/channels/{channel_id}/messages` with header
//!   `Authorization: Bot <token>` and JSON body `{"content": text}`.
//! - poll: `GET {base}/api/v10/channels/{channel_id}/messages?limit=N` for
//!   every channel in `allow` / `options["channels"]`, returning only messages
//!   not seen before (id cursor per channel).
//!
//! Default base: `https://discord.com`. `base_url` (field or option) overrides.

use super::common::{
    allowlist, base_url, detail, ensure_allowed, http_client, http_error_message, option,
    option_list, parse_msg_timestamp, redact, resolve_token,
};
use super::types::{Bridge, BridgeInbound, BridgeMessage, BridgeStatus};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use porcupine_core::{BridgeConfig, PorcupineError, Result};
use serde::Deserialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use tokio::sync::mpsc::UnboundedSender;

const DEFAULT_BASE: &str = "https://discord.com";
const GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
const API_VERSION: &str = "v10";
const MAX_CHUNK_CHARS: usize = 1950;
const MAX_ATTACHMENT_BYTES: u64 = 10 * 1024 * 1024;
/// Discord Gateway intents: GUILD_MESSAGES (1<<9) | DIRECT_MESSAGES (1<<12) | MESSAGE_CONTENT (1<<15).
const GATEWAY_INTENTS: u64 = (1 << 9) | (1 << 12) | (1 << 15);

/// Discord REST adapter.
pub struct DiscordBridge {
    cfg: BridgeConfig,
    token: Option<String>,
    base: String,
    client: Result<reqwest::Client>,
    seen: Mutex<HashMap<String, HashSet<String>>>,
    active: Mutex<bool>,
}

#[derive(Debug, Deserialize)]
struct DiscordAuthor {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    bot: bool,
}

#[derive(Debug, Deserialize)]
struct DiscordAttachment {
    #[serde(default)]
    id: String,
    #[serde(default)]
    filename: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    content_type: Option<String>,
    #[serde(default)]
    size: u64,
}

#[derive(Debug, Deserialize)]
struct DiscordMessage {
    id: String,
    #[serde(default)]
    channel_id: Option<String>,
    #[serde(default)]
    content: String,
    #[serde(default)]
    author: Option<DiscordAuthor>,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    attachments: Vec<DiscordAttachment>,
}

impl DiscordBridge {
    pub fn new(cfg: &BridgeConfig) -> Self {
        let token = resolve_token(cfg);
        let base = base_url(cfg, DEFAULT_BASE);
        let active = cfg.enabled && token.is_some();
        let client = http_client();
        if let Err(err) = &client {
            tracing::warn!(bridge = "discord", error = %err, "failed to build HTTP client");
        }
        Self {
            cfg: cfg.clone(),
            token,
            base,
            client,
            seen: Mutex::new(HashMap::new()),
            active: Mutex::new(active),
        }
    }

    fn configured(&self) -> bool {
        self.cfg.enabled && self.token.is_some()
    }

    fn client(&self) -> Result<&reqwest::Client> {
        self.client
            .as_ref()
            .map_err(|e| PorcupineError::Network(format!("discord bridge: {e}")))
    }

    fn token(&self) -> Result<&str> {
        self.token.as_deref().ok_or_else(|| {
            PorcupineError::Config(
                "discord bridge: no bot token (set bridges.discord.token or \
                 bridges.discord.token_env)"
                    .to_string(),
            )
        })
    }

    /// Channel ids to poll: `allow`, then `options["channels"]`.
    fn poll_channels(&self) -> Vec<String> {
        let mut chans = allowlist(&self.cfg);
        for ch in option_list(&self.cfg, "channels") {
            if !chans.contains(&ch) {
                chans.push(ch);
            }
        }
        chans
    }

    fn poll_limit(&self) -> usize {
        option(&self.cfg, "poll_limit")
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|v| *v > 0 && *v <= 100)
            .unwrap_or(5)
    }

    fn secrets(&self) -> Vec<Option<&str>> {
        vec![self.token.as_deref()]
    }

    /// Best-effort typing indicator (`POST /channels/{target}/typing`).
    pub async fn send_typing(&self, target: &str) {
        let Ok(token) = self.token() else { return };
        if ensure_allowed(&self.cfg, "discord", target).is_err() {
            return;
        }
        let Ok(client) = self.client() else { return };
        let url = format!("{}/api/{API_VERSION}/channels/{target}/typing", self.base);
        let _ = client
            .post(&url)
            .header("Authorization", format!("Bot {token}"))
            .send()
            .await;
    }

    /// Add a URL-encoded emoji reaction to a message (best-effort).
    pub async fn add_reaction(&self, target: &str, msg_id: &str, emoji_encoded: &str) {
        let Ok(token) = self.token() else { return };
        if ensure_allowed(&self.cfg, "discord", target).is_err() {
            return;
        }
        let Ok(client) = self.client() else { return };
        let url = format!(
            "{}/api/{API_VERSION}/channels/{target}/messages/{msg_id}/reactions/{emoji_encoded}/@me",
            self.base
        );
        let _ = client
            .put(&url)
            .header("Authorization", format!("Bot {token}"))
            .header("Content-Length", "0")
            .send()
            .await;
    }

    /// Remove our own URL-encoded emoji reaction from a message (best-effort).
    pub async fn remove_reaction(&self, target: &str, msg_id: &str, emoji_encoded: &str) {
        let Ok(token) = self.token() else { return };
        if ensure_allowed(&self.cfg, "discord", target).is_err() {
            return;
        }
        let Ok(client) = self.client() else { return };
        let url = format!(
            "{}/api/{API_VERSION}/channels/{target}/messages/{msg_id}/reactions/{emoji_encoded}/@me",
            self.base
        );
        let _ = client
            .delete(&url)
            .header("Authorization", format!("Bot {token}"))
            .send()
            .await;
    }

    /// Edit an existing bot message in place (`PATCH /channels/{target}/messages/{msg_id}`).
    pub async fn edit_message(&self, target: &str, msg_id: &str, text: &str) -> Result<()> {
        let token = self.token()?;
        ensure_allowed(&self.cfg, "discord", target)?;
        let client = self.client()?;
        let url = format!(
            "{}/api/{API_VERSION}/channels/{target}/messages/{msg_id}",
            self.base
        );
        let clipped: String = text.chars().take(MAX_CHUNK_CHARS).collect();
        let resp = client
            .patch(&url)
            .header("Authorization", format!("Bot {token}"))
            .json(&json!({ "content": clipped }))
            .send()
            .await
            .map_err(|e| PorcupineError::Network(format!("discord bridge: edit failed: {e}")))?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(PorcupineError::Network(http_error_message(
                "discord",
                status,
                &body,
                &self.secrets(),
            )));
        }
        Ok(())
    }

    /// Send a threaded reply (attaching `message_reference` on the first chunk)
    /// with code-fence-aware chunking.
    pub async fn send_reply(
        &self,
        target: &str,
        reply_to: Option<&str>,
        text: &str,
    ) -> Result<String> {
        let _ = self.token()?;
        ensure_allowed(&self.cfg, "discord", target)?;
        let chunks = chunk_message(text, MAX_CHUNK_CHARS);
        let mut last_id = String::new();
        for (i, chunk) in chunks.iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            let reference = if i == 0 { reply_to } else { None };
            last_id = self.post_chunk_ref(target, chunk, reference).await?;
        }
        Ok(last_id)
    }

    /// Post an interactive `Ask`-mode approval prompt to `target` with `✅`/`❌`
    /// reactions and poll for a non-bot user decision within `timeout_secs`.
    /// Returns `Some(true)` on `✅`, `Some(false)` on `❌`, or `None` on timeout.
    pub async fn request_reaction_approval(
        &self,
        target: &str,
        summary: &str,
        timeout_secs: u64,
    ) -> Option<bool> {
        let token = self.token().ok()?;
        ensure_allowed(&self.cfg, "discord", target).ok()?;
        let client = self.client().ok()?;
        let prompt = format!(
            "⚠️ **Approval needed**\n{summary}\n\nReact ✅ to approve or ❌ to deny ({timeout_secs}s timeout)."
        );
        let msg_id = self.send_reply(target, None, &prompt).await.ok()?;
        self.add_reaction(target, &msg_id, "%E2%9C%85").await;
        self.add_reaction(target, &msg_id, "%E2%9D%8C").await;

        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs.max(5));
        let approve_url = format!(
            "{}/api/{API_VERSION}/channels/{target}/messages/{msg_id}/reactions/%E2%9C%85",
            self.base
        );
        let deny_url = format!(
            "{}/api/{API_VERSION}/channels/{target}/messages/{msg_id}/reactions/%E2%9D%8C",
            self.base
        );
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            for (url, decision) in [(&approve_url, true), (&deny_url, false)] {
                if let Ok(resp) = client
                    .get(url)
                    .header("Authorization", format!("Bot {token}"))
                    .send()
                    .await
                {
                    if let Ok(users) = resp.json::<Vec<serde_json::Value>>().await {
                        let human_reacted = users.iter().any(|u| {
                            !u.get("bot").and_then(|v| v.as_bool()).unwrap_or(false)
                        });
                        if human_reacted {
                            let status_note = if decision {
                                format!("✅ Approved: {summary}")
                            } else {
                                format!("❌ Denied: {summary}")
                            };
                            let _ = self.edit_message(target, &msg_id, &status_note).await;
                            return Some(decision);
                        }
                    }
                }
            }
        }
        let _ = self
            .edit_message(target, &msg_id, &format!("⏱️ Timed out (denied): {summary}"))
            .await;
        None
    }

    /// True when this bridge points at live Discord (not a local mock base URL)
    /// and should use the real-time Gateway WebSocket.
    pub fn should_use_gateway(&self) -> bool {
        self.configured()
            && self.base == DEFAULT_BASE
            && option(&self.cfg, "transport")
                .map(|v| !v.eq_ignore_ascii_case("rest"))
                .unwrap_or(true)
    }

    /// Download supported image attachments locally so vision models can read
    /// screenshots sent from a phone via Discord.
    async fn download_image_attachments(
        &self,
        msg_id: &str,
        attachments: &[DiscordAttachment],
    ) -> Vec<String> {
        let Ok(client) = self.client() else {
            return Vec::new();
        };
        let mut saved = Vec::new();
        let tmp_dir = porcupine_core::Config::resolve_home_dir().join("tmp");
        let _ = std::fs::create_dir_all(&tmp_dir);
        for att in attachments {
            if att.url.is_empty() || att.size > MAX_ATTACHMENT_BYTES {
                continue;
            }
            let is_img = att
                .content_type
                .as_deref()
                .is_some_and(|ct| ct.starts_with("image/"))
                || std::path::Path::new(&att.filename)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_ascii_lowercase())
                    .is_some_and(|e| matches!(e.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp"));
            if !is_img {
                continue;
            }
            let safe_name: String = att
                .filename
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let file_name = if safe_name.is_empty() {
                format!("discord-{msg_id}-{}.png", att.id)
            } else {
                format!("discord-{msg_id}-{safe_name}")
            };
            let dest = tmp_dir.join(file_name);
            if let Ok(resp) = client.get(&att.url).send().await {
                if resp.status().is_success() {
                    if let Ok(bytes) = resp.bytes().await {
                        if (bytes.len() as u64) <= MAX_ATTACHMENT_BYTES
                            && std::fs::write(&dest, &bytes).is_ok()
                        {
                            saved.push(dest.display().to_string());
                        }
                    }
                }
            }
        }
        saved
    }

    /// Real-time Discord Gateway WebSocket loop (`<200ms` message pickup) with
    /// automatic heartbeat, reconnect backoff, and deduplication against REST.
    pub async fn run_gateway_loop(&self, tx: UnboundedSender<BridgeInbound>) {
        let Ok(token) = self.token().map(str::to_string) else {
            return;
        };
        let mut backoff_secs = 2u64;
        loop {
            if !*self.active.lock().unwrap_or_else(|e| e.into_inner()) {
                return;
            }
            let conn = tokio_tungstenite::connect_async(GATEWAY_URL).await;
            let (mut ws, _) = match conn {
                Ok(pair) => pair,
                Err(e) => {
                    tracing::warn!(bridge = "discord", error = %e, "gateway connect failed; retrying");
                    tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)).await;
                    backoff_secs = (backoff_secs * 2).min(30);
                    continue;
                }
            };

            let mut hb_interval = tokio::time::interval(std::time::Duration::from_secs(41));
            hb_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut identified = false;
            let mut awaiting_ack = false;
            let mut fatal_close = false;
            let mut seq: Option<u64> = None;

            loop {
                tokio::select! {
                    _ = hb_interval.tick(), if identified => {
                        if awaiting_ack {
                            tracing::warn!(bridge = "discord", "gateway heartbeat ACK missed; reconnecting");
                            break;
                        }
                        let hb = json!({ "op": 1, "d": seq }).to_string();
                        if ws.send(tokio_tungstenite::tungstenite::Message::Text(hb.into())).await.is_err() {
                            break;
                        }
                        awaiting_ack = true;
                    }
                    frame = ws.next() => {
                        let Some(Ok(msg)) = frame else { break };
                        if let tokio_tungstenite::tungstenite::Message::Close(Some(cf)) = &msg {
                            let code: u16 = cf.code.into();
                            if matches!(code, 4004 | 4010..=4014) {
                                tracing::error!(bridge = "discord", code, "fatal Discord gateway close code; stopping reconnect loop");
                                fatal_close = true;
                            }
                            break;
                        }
                        let tokio_tungstenite::tungstenite::Message::Text(raw) = msg else { continue };
                        let Ok(val) = serde_json::from_str::<serde_json::Value>(raw.as_str()) else { continue };
                        if let Some(s) = val.get("s").and_then(|v| v.as_u64()) {
                            seq = Some(s);
                        }
                        let op = val.get("op").and_then(|v| v.as_u64()).unwrap_or(99);
                        match op {
                            11 => {
                                awaiting_ack = false;
                            }
                            1 => {
                                // Server-initiated immediate heartbeat request.
                                let hb = json!({ "op": 1, "d": seq }).to_string();
                                if ws.send(tokio_tungstenite::tungstenite::Message::Text(hb.into())).await.is_err() {
                                    break;
                                }
                            }
                            10 => {
                                // HELLO: set heartbeat interval and IDENTIFY.
                                if let Some(ms) = val.pointer("/d/heartbeat_interval").and_then(|v| v.as_u64()) {
                                    hb_interval = tokio::time::interval(std::time::Duration::from_millis(ms.max(5000)));
                                    hb_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                                }
                                let identify = json!({
                                    "op": 2,
                                    "d": {
                                        "token": token,
                                        "intents": GATEWAY_INTENTS,
                                        "properties": {
                                            "os": std::env::consts::OS,
                                            "browser": "porcupine-rs",
                                            "device": "porcupine-rs"
                                        }
                                    }
                                }).to_string();
                                if ws.send(tokio_tungstenite::tungstenite::Message::Text(identify.into())).await.is_err() {
                                    break;
                                }
                                identified = true;
                                awaiting_ack = false;
                            }
                            7 | 9 => break, // RECONNECT / INVALID_SESSION
                            0 if val.get("t").and_then(|v| v.as_str()) == Some("READY") => {
                                backoff_secs = 2;
                            }
                            0 if val.get("t").and_then(|v| v.as_str()) == Some("MESSAGE_CREATE") => {
                                if let Some(d) = val.get("d") {
                                    if let Ok(dm) = serde_json::from_value::<DiscordMessage>(d.clone()) {
                                        if dm.author.as_ref().is_some_and(|a| a.bot) {
                                            continue;
                                        }
                                        let Some(ch) = dm.channel_id.clone() else { continue };
                                        let allowed = self.poll_channels();
                                        if !allowed.is_empty() && !allowed.iter().any(|c| c == &ch) {
                                            continue;
                                        }
                                        let already_seen = {
                                            let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
                                            !seen.entry(ch.clone()).or_default().insert(dm.id.clone())
                                        };
                                        if already_seen {
                                            continue;
                                        }
                                        let imgs = self.download_image_attachments(&dm.id, &dm.attachments).await;
                                        let mut text = dm.content.trim().to_string();
                                        for p in imgs {
                                            if !text.is_empty() {
                                                text.push('\n');
                                            }
                                            text.push_str(&format!("[attached image: {p}]"));
                                        }
                                        if text.is_empty() {
                                            continue;
                                        }
                                        let sender = dm
                                            .author
                                            .and_then(|a| a.username)
                                            .unwrap_or_else(|| "unknown".to_string());
                                        if tx
                                            .send(BridgeInbound {
                                                bridge: "discord".to_string(),
                                                sender,
                                                target: ch,
                                                text,
                                                message_id: Some(dm.id),
                                            })
                                            .is_err()
                                        {
                                            return;
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            if fatal_close {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)).await;
            backoff_secs = (backoff_secs * 2).min(30);
        }
    }

    /// Record currently-visible messages without emitting them so a daemon
    /// restart never replays old channel history.
    pub async fn prime_cursors(&self) {
        let _ = self.poll().await;
    }

    /// Default channel id (`options["default_target"]`, else first `allow` entry).
    pub fn default_channel(&self) -> Option<String> {
        option(&self.cfg, "default_target")
            .map(str::to_string)
            .or_else(|| self.poll_channels().into_iter().next())
    }

    async fn post_chunk(&self, target: &str, chunk: &str) -> Result<String> {
        self.post_chunk_ref(target, chunk, None).await
    }

    async fn post_chunk_ref(
        &self,
        target: &str,
        chunk: &str,
        reply_to: Option<&str>,
    ) -> Result<String> {
        let token = self.token()?;
        let client = self.client()?;
        let url = format!("{}/api/{API_VERSION}/channels/{target}/messages", self.base);
        let payload = match reply_to {
            Some(mid) => json!({
                "content": chunk,
                "message_reference": { "message_id": mid, "fail_if_not_exists": false }
            }),
            None => json!({ "content": chunk }),
        };
        for attempt in 0..2 {
            let resp = client
                .post(&url)
                .header("Authorization", format!("Bot {token}"))
                .json(&payload)
                .send()
                .await
                .map_err(|e| {
                    PorcupineError::Network(format!("discord bridge: send to {url} failed: {e}"))
                })?;
            let status = resp.status();
            let retry_hdr = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<f64>().ok());
            let body = resp.text().await.unwrap_or_default();
            if status.as_u16() == 429 && attempt == 0 {
                let parsed: serde_json::Value =
                    serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                let secs = parsed
                    .get("retry_after")
                    .and_then(|v| v.as_f64())
                    .or(retry_hdr)
                    .unwrap_or(1.5)
                    .clamp(0.25, 10.0);
                tokio::time::sleep(std::time::Duration::from_secs_f64(secs)).await;
                continue;
            }
            if !status.is_success() {
                return Err(PorcupineError::Network(http_error_message(
                    "discord",
                    status.as_u16(),
                    &body,
                    &self.secrets(),
                )));
            }
            let parsed: serde_json::Value =
                serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
            let id = parsed
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| format!("discord-{}", uuid::Uuid::new_v4().simple()));
            return Ok(id);
        }
        Err(PorcupineError::Network(
            "discord bridge: rate limited after retry".to_string(),
        ))
    }
}

#[async_trait]
impl Bridge for DiscordBridge {
    fn name(&self) -> &'static str {
        "discord"
    }

    fn is_configured(&self) -> bool {
        self.configured()
    }

    fn status(&self) -> BridgeStatus {
        let configured = self.configured();
        let channels = self.poll_channels();
        let why = if configured {
            format!(
                "REST bot at {} ({} channel(s) allowed: {})",
                self.base,
                channels.len(),
                if channels.is_empty() {
                    "none".to_string()
                } else {
                    channels.join(", ")
                }
            )
        } else if !self.cfg.enabled {
            "set bridges.discord.enabled = true".to_string()
        } else {
            "missing bot token (bridges.discord.token or token_env)".to_string()
        };
        BridgeStatus {
            name: "discord".to_string(),
            configured,
            active: *self.active.lock().unwrap_or_else(|e| e.into_inner()),
            detail: redact(&detail("discord", configured, &why), &self.secrets()),
        }
    }

    async fn send_message(&self, target: &str, text: &str) -> Result<String> {
        let _ = self.token()?;
        ensure_allowed(&self.cfg, "discord", target)?;
        let chunks = chunk_message(text, MAX_CHUNK_CHARS);
        let mut last_id = String::new();
        for (i, chunk) in chunks.iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            last_id = self.post_chunk(target, chunk).await?;
        }
        Ok(last_id)
    }

    async fn poll(&self) -> Result<Vec<BridgeMessage>> {
        if !self.configured() {
            return Ok(Vec::new());
        }
        let token = self.token()?;
        let client = self.client()?;
        let limit = self.poll_limit();
        let mut out: Vec<BridgeMessage> = Vec::new();
        for channel in self.poll_channels() {
            let url = format!(
                "{}/api/{API_VERSION}/channels/{channel}/messages?limit={limit}",
                self.base
            );
            let resp = client
                .get(&url)
                .header("Authorization", format!("Bot {token}"))
                .send()
                .await
                .map_err(|e| {
                    PorcupineError::Network(format!("discord bridge: poll {url} failed: {e}"))
                })?;
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                return Err(PorcupineError::Network(http_error_message(
                    "discord",
                    status.as_u16(),
                    &body,
                    &self.secrets(),
                )));
            }
            let messages: Vec<DiscordMessage> = serde_json::from_str(&body).map_err(|e| {
                PorcupineError::Json(format!("discord bridge: channel {channel}: {e}"))
            })?;
            let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            let entry = seen.entry(channel.clone()).or_default();
            // Discord returns newest-first; skip bot-authored messages (prevents
            // infinite self-reply loops) and walk oldest-first so consumers see
            // messages in arrival order.
            let mut fresh: Vec<BridgeMessage> = Vec::new();
            for m in messages {
                if entry.contains(&m.id) {
                    continue;
                }
                if m.author.as_ref().is_some_and(|a| a.bot) {
                    entry.insert(m.id);
                    continue;
                }
                fresh.push(BridgeMessage {
                    sender: m
                        .author
                        .and_then(|a| a.username)
                        .unwrap_or_else(|| "unknown".to_string()),
                    timestamp: m.timestamp.as_deref().and_then(parse_msg_timestamp),
                    id: m.id,
                    text: m.content,
                });
            }
            fresh.reverse();
            for msg in &fresh {
                entry.insert(msg.id.clone());
            }
            // Bound the cursor so a long-lived process cannot grow forever,
            // retaining the 64 NEWEST snowflake IDs (not oldest) to prevent replay.
            if entry.len() > 512 {
                let mut newest: Vec<String> = messages_ids(entry);
                newest.sort_by(|a, b| {
                    a.parse::<u64>()
                        .unwrap_or(0)
                        .cmp(&b.parse::<u64>().unwrap_or(0))
                        .then_with(|| a.cmp(b))
                });
                entry.clear();
                for id in newest.iter().rev().take(64) {
                    entry.insert(id.clone());
                }
            }
            out.extend(fresh);
        }
        Ok(out)
    }

    async fn shutdown(&self) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
}

/// Split a message into Discord-safe chunks (`<= max_chars` Unicode scalars),
/// preferring newline or space boundaries when possible.
pub fn chunk_message(text: &str, max_chars: usize) -> Vec<String> {
    if text.chars().count() <= max_chars {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if rest.chars().count() <= max_chars {
            out.push(rest.to_string());
            break;
        }
        let byte_limit = rest
            .char_indices()
            .nth(max_chars)
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        let slice = &rest[..byte_limit];
        let split_at = slice
            .rfind('\n')
            .or_else(|| slice.rfind(' '))
            .filter(|&i| i > byte_limit / 3)
            .unwrap_or(byte_limit);
        out.push(rest[..split_at].trim_end().to_string());
        rest = rest[split_at..].trim_start_matches(['\n', ' ']);
    }
    out.into_iter().filter(|s| !s.is_empty()).collect()
}

fn messages_ids(set: &HashSet<String>) -> Vec<String> {
    let mut ids: Vec<String> = set.iter().cloned().collect();
    ids.sort();
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconfigured_without_token() {
        let mut cfg = BridgeConfig {
            enabled: true,
            ..BridgeConfig::default()
        };
        cfg.token = None;
        let bridge = DiscordBridge::new(&cfg);
        assert!(!bridge.is_configured());
        assert!(!bridge.status().configured);
        assert!(bridge.status().detail.contains("token"));
    }

    #[test]
    fn configured_with_token_and_channel_list() {
        let cfg = BridgeConfig {
            enabled: true,
            token: Some("tok-123456".to_string()),
            allow: vec!["chan-1".to_string()],
            ..BridgeConfig::default()
        };
        let bridge = DiscordBridge::new(&cfg);
        assert!(bridge.is_configured());
        let status = bridge.status();
        assert!(status.configured);
        assert!(status.active);
        assert!(!status.detail.contains("tok-123456"));
        assert!(status.detail.contains("chan-1"));
    }

    #[test]
    fn poll_channels_includes_option_list() {
        let cfg = BridgeConfig {
            enabled: true,
            token: Some("t".to_string()),
            allow: vec!["a".to_string()],
            ..BridgeConfig::default()
        };
        let mut cfg = cfg;
        cfg.options
            .insert("channels".to_string(), "a,b".to_string());
        let bridge = DiscordBridge::new(&cfg);
        assert_eq!(
            bridge.poll_channels(),
            vec!["a".to_string(), "b".to_string()]
        );
    }
}
