//! Bridge tools exposed to the agent: `email`, `x`, `voice`.
//!
//! Each tool wraps one adapter and returns a clean, actionable message (never
//! a panic and never a network call) when its bridge is unconfigured.

use super::discord::DiscordBridge;
use super::email::EmailBridge;
use super::types::Bridge;
use super::voice::VoiceBridge;
use super::x::XBridge;
use async_trait::async_trait;
use porcupine_core::{
    PorcupineError, Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait,
};
use serde_json::{json, Value};
use std::sync::Arc;

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn req_str(args: &Value, tool: &str, key: &str) -> Result<String> {
    opt_str(args, key).ok_or_else(|| PorcupineError::ToolArgs {
        tool: tool.to_string(),
        message: format!("missing required argument `{key}`"),
    })
}

fn opt_usize(args: &Value, key: &str) -> Option<usize> {
    args.get(key)
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .filter(|v| *v > 0)
        .map(|v| v.min(100))
}

fn action(args: &Value, tool: &str, allowed: &[&str], default: &str) -> Result<String> {
    match opt_str(args, "action") {
        None => Ok(default.to_string()),
        Some(a) => {
            let lower = a.to_ascii_lowercase();
            if allowed.contains(&lower.as_str()) {
                Ok(lower)
            } else {
                Err(PorcupineError::ToolArgs {
                    tool: tool.to_string(),
                    message: format!(
                        "unknown action `{a}` (expected one of: {})",
                        allowed.join(", ")
                    ),
                })
            }
        }
    }
}

fn not_configured(tool: &str, setup: &str, detail: &str) -> ToolOutput {
    ToolOutput::error(format!(
        "The `{tool}` tool is not configured. {setup} Current state: {detail}"
    ))
}

// ---------------------------------------------------------------------------
// discord
// ---------------------------------------------------------------------------

/// `discord` tool: send a message or proactive update to a Discord channel.
pub struct DiscordTool {
    bridge: Arc<DiscordBridge>,
}

impl DiscordTool {
    pub fn new(bridge: Arc<DiscordBridge>) -> Self {
        Self { bridge }
    }
}

#[async_trait]
impl ToolTrait for DiscordTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "discord".to_string(),
            description: "Send a message or proactive notification to Discord via the configured \
                bot. Actions: send (message, optional channel_id — defaults to configured channel), \
                status. Requires bridges.enabled = true and bridges.discord in settings.json."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["send", "status"] },
                    "message": { "type": "string", "description": "Message text to send" },
                    "channel_id": { "type": "string", "description": "Optional Discord channel id (defaults to configured channel)" }
                },
                "required": ["action"]
            }),
            risk: ToolRisk::Mutating,
            category: "bridge".to_string(),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let act = action(&args, "discord", &["send", "status"], "send")?;
        if act == "status" {
            let st = self.bridge.status();
            return Ok(ToolOutput::ok(format!(
                "discord configured={} active={} ({})",
                st.configured, st.active, st.detail
            )));
        }
        if !self.bridge.is_configured() {
            return Ok(not_configured(
                "discord",
                "Set bridges.enabled = true, bridges.discord.enabled = true, bridges.discord.token_env (e.g. DISCORD_BOT_TOKEN), and run `/proactive channel <id>`.",
                &self.bridge.status().detail,
            ));
        }
        let message = req_str(&args, "discord", "message")?;
        let target = opt_str(&args, "channel_id")
            .or_else(|| self.bridge.default_channel())
            .ok_or_else(|| PorcupineError::ToolArgs {
                tool: "discord".to_string(),
                message: "missing `channel_id` and no default Discord channel configured"
                    .to_string(),
            })?;
        let id = self.bridge.send_message(&target, &message).await?;
        Ok(ToolOutput::ok(format!(
            "sent Discord message {id} to channel {target}"
        )))
    }
}

// ---------------------------------------------------------------------------
// email
// ---------------------------------------------------------------------------

/// `email` tool: send or list mail through the configured mail gateway.
pub struct EmailTool {
    bridge: Arc<EmailBridge>,
}

impl EmailTool {
    pub fn new(bridge: Arc<EmailBridge>) -> Self {
        Self { bridge }
    }
}

#[async_trait]
impl ToolTrait for EmailTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "email".to_string(),
            description: "Send or list email through the configured Porcupine mail gateway. \
                Actions: send (to, subject, body), list (limit), status. Requires \
                bridges.email in settings.json (base_url + optional token/from/to)."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["send", "list", "status"],
                        "description": "Operation to perform (default: status)."
                    },
                    "to": { "type": "string", "description": "Recipient address for `send`." },
                    "subject": { "type": "string", "description": "Subject line for `send`." },
                    "body": { "type": "string", "description": "Plain-text body for `send`." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100,
                               "description": "Maximum messages for `list` (default 10)." }
                },
                "additionalProperties": false
            }),
            risk: ToolRisk::Mutating,
            category: "bridges".to_string(),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let act = action(&args, "email", &["send", "list", "status"], "status")?;
        if act == "status" {
            let status = self.bridge.status();
            return Ok(ToolOutput::ok(format!(
                "email: configured={} active={} detail={}",
                status.configured, status.active, status.detail
            )));
        }
        if !self.bridge.is_configured() {
            return Ok(not_configured(
                "email",
                "Configure bridges.email in settings.json: set \"enabled\": true and \
                 \"base_url\" to your mail gateway (e.g. http://127.0.0.1:8787), optionally \
                 \"token_env\" plus options from/to.",
                &self.bridge.status().detail,
            ));
        }
        match act.as_str() {
            "send" => {
                let to = opt_str(&args, "to")
                    .or_else(|| self.bridge.default_to().map(str::to_string))
                    .ok_or_else(|| PorcupineError::ToolArgs {
                        tool: "email".to_string(),
                        message: "missing `to` (and no bridges.email.options.to default)"
                            .to_string(),
                    })?;
                let body = req_str(&args, "email", "body")?;
                let subject = opt_str(&args, "subject").unwrap_or_else(|| {
                    body.lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .unwrap_or("Porcupine message")
                        .chars()
                        .take(60)
                        .collect()
                });
                let id = self.bridge.send_email(&to, &subject, &body).await?;
                Ok(ToolOutput::ok(format!("sent email to {to} (id: {id})")))
            }
            _ => {
                let limit = opt_usize(&args, "limit");
                let messages = self.bridge.list_messages(limit).await?;
                if messages.is_empty() {
                    return Ok(ToolOutput::ok("no messages"));
                }
                let mut out = String::new();
                for msg in &messages {
                    out.push_str(&format!("- [{}] {}\n", msg.id, msg.sender));
                    for line in msg.text.lines() {
                        out.push_str(&format!("    {line}\n"));
                    }
                }
                Ok(ToolOutput::ok(out))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// x
// ---------------------------------------------------------------------------

/// `x` tool: post a tweet or search recent tweets.
pub struct XTool {
    bridge: Arc<XBridge>,
}

impl XTool {
    pub fn new(bridge: Arc<XBridge>) -> Self {
        Self { bridge }
    }
}

#[async_trait]
impl ToolTrait for XTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "x".to_string(),
            description: "Post to X (Twitter) or search recent tweets via the X API v2 \
                adapter. Actions: post (text), search (query, limit), status. Requires \
                bridges.x in settings.json (enabled + bearer token)."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["post", "search", "status"],
                        "description": "Operation to perform (default: status)."
                    },
                    "text": { "type": "string", "maxLength": 280,
                              "description": "Tweet text for `post`." },
                    "query": { "type": "string", "description": "Search query for `search`." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100,
                               "description": "Max results for `search` (default 10)." }
                },
                "additionalProperties": false
            }),
            risk: ToolRisk::Mutating,
            category: "bridges".to_string(),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let act = action(&args, "x", &["post", "search", "status"], "status")?;
        if act == "status" {
            let status = self.bridge.status();
            return Ok(ToolOutput::ok(format!(
                "x: configured={} active={} detail={}",
                status.configured, status.active, status.detail
            )));
        }
        if !self.bridge.is_configured() {
            return Ok(not_configured(
                "x",
                "Configure bridges.x in settings.json: set \"enabled\": true and provide a \
                 bearer token via \"token_env\" (or \"token\"), e.g. \
                 \"token_env\": \"X_BEARER_TOKEN\".",
                &self.bridge.status().detail,
            ));
        }
        match act.as_str() {
            "post" => {
                let text = req_str(&args, "x", "text")?;
                let id = self.bridge.post_tweet(&text).await?;
                Ok(ToolOutput::ok(format!(
                    "posted tweet {id} (https://x.com/i/web/status/{id})"
                )))
            }
            _ => {
                let query = req_str(&args, "x", "query")?;
                let posts = self.bridge.search(&query).await?;
                if posts.is_empty() {
                    return Ok(ToolOutput::ok(format!("no results for `{query}`")));
                }
                let limit = opt_usize(&args, "limit").unwrap_or(posts.len());
                let mut out = String::new();
                for post in posts.iter().take(limit) {
                    out.push_str(&format!("- [{}] {}\n", post.id, post.text));
                }
                Ok(ToolOutput::ok(out))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// voice
// ---------------------------------------------------------------------------

/// `voice` tool: speak text (TTS) or transcribe an audio file (STT).
pub struct VoiceTool {
    bridge: Arc<VoiceBridge>,
}

impl VoiceTool {
    pub fn new(bridge: Arc<VoiceBridge>) -> Self {
        Self { bridge }
    }
}

#[async_trait]
impl ToolTrait for VoiceTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "voice".to_string(),
            description: "Speak text with the system TTS voice or transcribe an audio file \
                through the configured speech-to-text endpoint. Actions: speak (text), \
                transcribe (path), status. Requires bridges.voice in settings.json."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["speak", "transcribe", "status"],
                        "description": "Operation to perform (default: status)."
                    },
                    "text": { "type": "string", "description": "Text to speak for `speak`." },
                    "path": { "type": "string",
                              "description": "Audio file path for `transcribe`." }
                },
                "additionalProperties": false
            }),
            risk: ToolRisk::Mutating,
            category: "bridges".to_string(),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let act = action(&args, "voice", &["speak", "transcribe", "status"], "status")?;
        if act == "status" {
            let status = self.bridge.status();
            return Ok(ToolOutput::ok(format!(
                "voice: configured={} active={} detail={}",
                status.configured, status.active, status.detail
            )));
        }
        if !self.bridge.is_configured() {
            return Ok(not_configured(
                "voice",
                "Configure bridges.voice in settings.json: set \"enabled\": true and either \
                 a \"base_url\" for speech-to-text (POST /stt) or run on macOS (the `say` \
                 binary) / set options.say_bin.",
                &self.bridge.status().detail,
            ));
        }
        match act.as_str() {
            "speak" => {
                let text = req_str(&args, "voice", "text")?;
                let ack = self.bridge.speak_text(&text).await?;
                Ok(ToolOutput::ok(format!("spoken: {ack}")))
            }
            _ => {
                let raw = req_str(&args, "voice", "path")?;
                let path = if std::path::Path::new(&raw).is_absolute() {
                    std::path::PathBuf::from(&raw)
                } else {
                    ctx.cwd.join(&raw)
                };
                if !path.is_file() {
                    return Err(PorcupineError::ToolArgs {
                        tool: "voice".to_string(),
                        message: format!("audio file not found: {}", path.display()),
                    });
                }
                let text = self
                    .bridge
                    .transcribe_file(&path.display().to_string())
                    .await?;
                Ok(ToolOutput::ok(format!("transcript: {text}")))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use porcupine_core::BridgeConfig;

    fn ctx() -> ToolContext {
        ToolContext::new("test", std::env::temp_dir())
    }

    #[tokio::test]
    async fn unconfigured_tools_return_actionable_messages() {
        let email = EmailTool::new(Arc::new(EmailBridge::new(&BridgeConfig::default())));
        let out = email
            .execute(
                json!({"action": "send", "to": "a@b.c", "body": "x"}),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("bridges.email"), "{}", out.content);

        let x = XTool::new(Arc::new(XBridge::new(&BridgeConfig::default())));
        let out = x
            .execute(json!({"action": "post", "text": "hi"}), &ctx())
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("bridges.x"), "{}", out.content);

        let voice = VoiceTool::new(Arc::new(VoiceBridge::new(&BridgeConfig::default())));
        let out = voice
            .execute(json!({"action": "speak", "text": "hi"}), &ctx())
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("bridges.voice"), "{}", out.content);
    }

    #[tokio::test]
    async fn status_action_always_works() {
        let email = EmailTool::new(Arc::new(EmailBridge::new(&BridgeConfig::default())));
        let out = email
            .execute(json!({"action": "status"}), &ctx())
            .await
            .unwrap();
        assert!(!out.is_error);
        assert!(out.content.contains("configured=false"), "{}", out.content);
    }

    #[tokio::test]
    async fn unknown_action_is_a_tool_args_error() {
        let x = XTool::new(Arc::new(XBridge::new(&BridgeConfig::default())));
        let err = x
            .execute(json!({"action": "bogus"}), &ctx())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown action"), "{err}");
    }

    #[test]
    fn definitions_declare_object_schemas() {
        let email = EmailTool::new(Arc::new(EmailBridge::new(&BridgeConfig::default())));
        let def = email.definition();
        assert_eq!(def.name, "email");
        assert_eq!(def.parameters["type"], "object");
        assert_eq!(def.risk, ToolRisk::Mutating);
        assert!(def.parameters["properties"]["action"]["enum"].is_array());
    }
}
