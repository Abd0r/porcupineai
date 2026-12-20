//! Voice bridge: text-to-speech through the platform `say` command and
//! speech-to-text through an HTTP STT endpoint.
//!
//! - TTS: `say <text>` (macOS); `options["say_bin"]` overrides the binary so
//!   the adapter is driveable on any OS (and testable with a stub).
//! - STT: `POST {base}/stt` with the audio bytes as the request body and
//!   `Authorization: Bearer <token>` when a token is configured; the response
//!   JSON is `{"text": "..."}`.
//!
//! Configured = enabled && (a usable `say` binary OR an STT base URL).
//! `poll()` always returns an empty list: voice is a request/response bridge.

use super::common::{
    detail, http_client, http_error_message, option, redact, resolve_token, run_command, which,
};
use super::types::{Bridge, BridgeMessage, BridgeStatus};
use async_trait::async_trait;
use porcupine_core::{BridgeConfig, PorcupineError, Result};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

const TTS_TIMEOUT: Duration = Duration::from_secs(120);
const STT_TIMEOUT: Duration = Duration::from_secs(90);

/// Voice adapter.
pub struct VoiceBridge {
    cfg: BridgeConfig,
    token: Option<String>,
    base: Option<String>,
    say: Option<PathBuf>,
    client: Result<reqwest::Client>,
    active: Mutex<bool>,
}

impl VoiceBridge {
    pub fn new(cfg: &BridgeConfig) -> Self {
        let token = resolve_token(cfg);
        let base = stt_base(cfg);
        let say = resolve_say(cfg);
        let client = http_client();
        if let Err(err) = &client {
            tracing::warn!(bridge = "voice", error = %err, "failed to build HTTP client");
        }
        let active = cfg.enabled && (say.is_some() || base.is_some());
        Self {
            cfg: cfg.clone(),
            token,
            base,
            say,
            client,
            active: Mutex::new(active),
        }
    }

    fn configured(&self) -> bool {
        self.cfg.enabled && (self.say.is_some() || self.base.is_some())
    }

    /// True when a usable TTS binary is available.
    pub fn tts_available(&self) -> bool {
        self.say.is_some()
    }

    /// True when an STT endpoint is configured.
    pub fn stt_available(&self) -> bool {
        self.base.is_some()
    }

    fn client(&self) -> Result<&reqwest::Client> {
        self.client
            .as_ref()
            .map_err(|e| PorcupineError::Network(format!("voice bridge: {e}")))
    }

    fn secrets(&self) -> Vec<Option<&str>> {
        vec![self.token.as_deref()]
    }

    /// Speak `text` through the `say` binary; returns the command ack.
    pub async fn speak_text(&self, text: &str) -> Result<String> {
        let text = text.trim();
        if text.is_empty() {
            return Err(PorcupineError::ToolArgs {
                tool: "voice".to_string(),
                message: "nothing to speak (empty text)".to_string(),
            });
        }
        let bin = self.say.as_ref().ok_or_else(|| {
            PorcupineError::Config(
                "voice bridge: TTS unavailable (no `say` binary on this host; set \
                 bridges.voice.options.say_bin or use action=transcribe)"
                    .to_string(),
            )
        })?;
        let mut args: Vec<String> = Vec::new();
        if let Some(voice) = option(&self.cfg, "voice") {
            args.push("-v".to_string());
            args.push(voice.to_string());
        }
        if let Some(rate) = option(&self.cfg, "rate") {
            args.push("-r".to_string());
            args.push(rate.to_string());
        }
        args.push("--".to_string());
        args.push(text.to_string());
        let out = run_command("voice bridge", bin, &args, TTS_TIMEOUT).await?;
        Ok(if out.is_empty() {
            format!("spoke {} chars", text.chars().count())
        } else {
            out
        })
    }

    /// Transcribe an audio file through the HTTP STT endpoint.
    pub async fn transcribe_file(&self, path: &str) -> Result<String> {
        let base = self.base.as_deref().ok_or_else(|| {
            PorcupineError::Config(
                "voice bridge: STT unavailable (set bridges.voice.base_url to the STT endpoint)"
                    .to_string(),
            )
        })?;
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|e| PorcupineError::Io(format!("voice bridge: read {path}: {e}")))?;
        if bytes.is_empty() {
            return Err(PorcupineError::ToolArgs {
                tool: "voice".to_string(),
                message: format!("audio file {path} is empty"),
            });
        }
        let client = self.client()?;
        let url = format!("{base}/stt");
        let mut req = client
            .post(&url)
            .header("Content-Type", "application/octet-stream")
            .header("X-Audio-Path", sanitize_header(path))
            .timeout(STT_TIMEOUT)
            .body(bytes);
        if let Some(tok) = self.token.as_deref() {
            req = req.bearer_auth(tok);
        }
        let resp = req.send().await.map_err(|e| {
            PorcupineError::Network(format!("voice bridge: POST {url} failed: {e}"))
        })?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(PorcupineError::Network(http_error_message(
                "voice",
                status.as_u16(),
                &body,
                &self.secrets(),
            )));
        }
        let parsed: serde_json::Value = serde_json::from_str(&body)
            .map_err(|e| PorcupineError::Json(format!("voice bridge: stt response: {e}")))?;
        let text = parsed
            .get("text")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| {
                PorcupineError::Json("voice bridge: stt response missing `text`".to_string())
            })?;
        Ok(text)
    }
}

fn stt_base(cfg: &BridgeConfig) -> Option<String> {
    let raw = cfg
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| option(cfg, "base_url"))
        .or_else(|| option(cfg, "stt_url"));
    raw.map(|s| s.trim_end_matches('/').to_string())
}

fn resolve_say(cfg: &BridgeConfig) -> Option<PathBuf> {
    if let Some(injected) = option(cfg, "say_bin") {
        return which(injected);
    }
    if !cfg!(target_os = "macos") {
        return None;
    }
    which("say")
}

/// Strip characters that cannot appear in an HTTP header value.
fn sanitize_header(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(256)
        .collect()
}

#[async_trait]
impl Bridge for VoiceBridge {
    fn name(&self) -> &'static str {
        "voice"
    }

    fn is_configured(&self) -> bool {
        self.configured()
    }

    fn status(&self) -> BridgeStatus {
        let configured = self.configured();
        let mut parts: Vec<String> = Vec::new();
        if self.tts_available() {
            parts.push(format!(
                "TTS via {}",
                self.say
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            ));
        } else {
            parts.push("TTS unavailable".to_string());
        }
        if let Some(base) = &self.base {
            parts.push(format!("STT at {base}/stt"));
        } else {
            parts.push("STT unavailable".to_string());
        }
        let why = if configured {
            parts.join(", ")
        } else if !self.cfg.enabled {
            format!("set bridges.voice.enabled = true ({})", parts.join(", "))
        } else {
            parts.join(", ")
        };
        BridgeStatus {
            name: "voice".to_string(),
            configured,
            active: *self.active.lock().unwrap_or_else(|e| e.into_inner()),
            detail: redact(&detail("voice", configured, &why), &self.secrets()),
        }
    }

    /// Voice outbound delivery speaks `text`; `target` is ignored.
    async fn send_message(&self, _target: &str, text: &str) -> Result<String> {
        self.speak_text(text).await
    }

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
    fn unconfigured_when_nothing_is_available() {
        let cfg = BridgeConfig {
            enabled: true,
            ..BridgeConfig::default()
        };
        let bridge = VoiceBridge::new(&cfg);
        if !cfg!(target_os = "macos") {
            assert!(!bridge.is_configured());
            assert!(bridge.status().detail.contains("TTS unavailable"));
        }
        assert_eq!(bridge.name(), "voice");
    }

    #[test]
    fn stt_base_url_configures_the_bridge() {
        let cfg = BridgeConfig {
            enabled: true,
            base_url: Some("http://127.0.0.1:9/".to_string()),
            token: Some("voice-secret-token".to_string()),
            ..BridgeConfig::default()
        };
        let bridge = VoiceBridge::new(&cfg);
        assert!(bridge.is_configured());
        let status = bridge.status();
        assert!(status.configured);
        assert!(
            status.detail.contains("STT at http://127.0.0.1:9/stt"),
            "{}",
            status.detail
        );
        assert!(!status.detail.contains("voice-secret-token"));
    }

    #[tokio::test]
    async fn empty_text_is_rejected() {
        let cfg = BridgeConfig {
            enabled: true,
            base_url: Some("http://127.0.0.1:9".to_string()),
            ..BridgeConfig::default()
        };
        let bridge = VoiceBridge::new(&cfg);
        let err = bridge.speak_text("  ").await.unwrap_err();
        assert!(err.to_string().contains("empty"), "{err}");
    }

    #[test]
    fn header_values_are_sanitized() {
        assert_eq!(sanitize_header("a\r\nb"), "ab");
    }
}
