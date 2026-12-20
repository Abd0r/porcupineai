//! `BridgeManager`: owns the six adapters, enforces the master switch and the
//! allowlist, exposes status snapshots, the bridge tools and the poll loops.

use super::common::{allowlist, ensure_allowed, poll_interval};
use super::discord::DiscordBridge;
use super::email::EmailBridge;
use super::imessage::IMessageBridge;
use super::telegram::TelegramBridge;
use super::tools::{DiscordTool, EmailTool, VoiceTool, XTool};
use super::types::{Bridge, BridgeInbound, BridgeMessage, BridgeStatus};
use super::voice::VoiceBridge;
use super::x::XBridge;
use porcupine_core::{BridgeConfig, BridgesConfig, PorcupineError, Result, ToolTrait};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;

/// Stable adapter order used by `statuses()` and `list()`.
pub const BRIDGE_ORDER: [&str; 6] = ["discord", "telegram", "imessage", "email", "x", "voice"];

/// Default poll cadence when no `poll_interval_ms` option is set.
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Holds the six bridge adapters, the master switch and the raw configs.
pub struct BridgeManager {
    enabled: bool,
    discord_cfg: BridgeConfig,
    telegram_cfg: BridgeConfig,
    imessage_cfg: BridgeConfig,
    email_cfg: BridgeConfig,
    x_cfg: BridgeConfig,
    voice_cfg: BridgeConfig,
    discord: Arc<DiscordBridge>,
    telegram: Arc<TelegramBridge>,
    imessage: Arc<IMessageBridge>,
    email: Arc<EmailBridge>,
    x: Arc<XBridge>,
    voice: Arc<VoiceBridge>,
}

impl BridgeManager {
    /// Build the manager from configuration. Tokens resolve as
    /// `cfg.token` then `env(cfg.token_env)`; missing tokens fail closed (the
    /// adapter reports `configured = false` and every call errors cleanly).
    pub fn from_config(cfg: &BridgesConfig) -> Self {
        Self {
            enabled: cfg.enabled,
            discord_cfg: cfg.discord.clone(),
            telegram_cfg: cfg.telegram.clone(),
            imessage_cfg: cfg.imessage.clone(),
            email_cfg: cfg.email.clone(),
            x_cfg: cfg.x.clone(),
            voice_cfg: cfg.voice.clone(),
            discord: Arc::new(DiscordBridge::new(&cfg.discord)),
            telegram: Arc::new(TelegramBridge::new(&cfg.telegram)),
            imessage: Arc::new(IMessageBridge::new(&cfg.imessage)),
            email: Arc::new(EmailBridge::new(&cfg.email)),
            x: Arc::new(XBridge::new(&cfg.x)),
            voice: Arc::new(VoiceBridge::new(&cfg.voice)),
        }
    }

    /// Master switch from `bridges.enabled`.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    fn adapters(&self) -> [(Arc<dyn Bridge>, &BridgeConfig); 6] {
        [
            (self.discord.clone(), &self.discord_cfg),
            (self.telegram.clone(), &self.telegram_cfg),
            (self.imessage.clone(), &self.imessage_cfg),
            (self.email.clone(), &self.email_cfg),
            (self.x.clone(), &self.x_cfg),
            (self.voice.clone(), &self.voice_cfg),
        ]
    }

    /// Status for all six bridges, in stable order:
    /// discord, telegram, imessage, email, x, voice.
    pub fn statuses(&self) -> Vec<BridgeStatus> {
        self.adapters()
            .iter()
            .map(|(adapter, _)| adapter.status())
            .collect()
    }

    /// All adapters in stable order.
    pub fn list(&self) -> Vec<Arc<dyn Bridge>> {
        self.adapters()
            .iter()
            .map(|(adapter, _)| adapter.clone())
            .collect()
    }

    /// Look one adapter up by name (case-insensitive).
    pub fn get(&self, name: &str) -> Option<Arc<dyn Bridge>> {
        let needle = name.trim().to_ascii_lowercase();
        self.adapters()
            .into_iter()
            .find(|(adapter, _)| adapter.name() == needle)
            .map(|(adapter, _)| adapter)
    }

    /// True when at least one adapter is fully configured.
    pub fn any_configured(&self) -> bool {
        self.adapters()
            .iter()
            .any(|(adapter, _)| adapter.is_configured())
    }

    /// Names of configured adapters (stable order).
    pub fn configured_names(&self) -> Vec<&'static str> {
        self.adapters()
            .into_iter()
            .filter(|(adapter, _)| adapter.is_configured())
            .map(|(adapter, _)| adapter.name())
            .collect()
    }

    /// Typed handle to the discord adapter.
    pub fn discord(&self) -> Arc<DiscordBridge> {
        self.discord.clone()
    }

    /// Typed handle to the telegram adapter.
    pub fn telegram(&self) -> Arc<TelegramBridge> {
        self.telegram.clone()
    }

    /// Typed handle to the imessage adapter.
    pub fn imessage(&self) -> Arc<IMessageBridge> {
        self.imessage.clone()
    }

    /// Typed handle to the email adapter.
    pub fn email(&self) -> Arc<EmailBridge> {
        self.email.clone()
    }

    /// Typed handle to the x adapter.
    pub fn x(&self) -> Arc<XBridge> {
        self.x.clone()
    }

    /// Typed handle to the voice adapter.
    pub fn voice(&self) -> Arc<VoiceBridge> {
        self.voice.clone()
    }

    /// The bridge tools (`email`, `x`, `voice`, `discord`). Always present; each
    /// returns an actionable "not configured" message until its bridge is set
    /// up (see `bridges.<name>` in `settings.json`).
    pub fn tools(&self) -> Vec<Arc<dyn ToolTrait>> {
        vec![
            Arc::new(EmailTool::new(self.email.clone())) as Arc<dyn ToolTrait>,
            Arc::new(XTool::new(self.x.clone())) as Arc<dyn ToolTrait>,
            Arc::new(VoiceTool::new(self.voice.clone())) as Arc<dyn ToolTrait>,
            Arc::new(DiscordTool::new(self.discord.clone())) as Arc<dyn ToolTrait>,
        ]
    }

    fn cfg_for(&self, name: &str) -> Option<&BridgeConfig> {
        match name {
            "discord" => Some(&self.discord_cfg),
            "telegram" => Some(&self.telegram_cfg),
            "imessage" => Some(&self.imessage_cfg),
            "email" => Some(&self.email_cfg),
            "x" => Some(&self.x_cfg),
            "voice" => Some(&self.voice_cfg),
            _ => None,
        }
    }

    /// Allowlisted targets for one bridge (for `/api/bridges` and CLI output).
    /// Empty = no restriction.
    pub fn allowlist_for(&self, name: &str) -> Vec<String> {
        self.cfg_for(name).map(allowlist).unwrap_or_default()
    }

    /// Send `text` to `target` through `bridge`. Fail-closed: enforces the
    /// master switch, the adapter's configured state and the bridge allowlist
    /// (a non-empty allowlist rejects any target not listed).
    pub async fn send(&self, bridge: &str, target: &str, text: &str) -> Result<String> {
        let name = bridge.trim().to_ascii_lowercase();
        let adapter = self.get(&name).ok_or_else(|| {
            PorcupineError::Config(format!(
                "unknown bridge '{bridge}' (known: {})",
                BRIDGE_ORDER.join(", ")
            ))
        })?;
        if !self.enabled {
            return Err(PorcupineError::Config(
                "bridges are disabled (set bridges.enabled = true in settings.json)".to_string(),
            ));
        }
        if !adapter.is_configured() {
            return Err(PorcupineError::Config(format!(
                "{} bridge is not configured: {}",
                adapter.name(),
                adapter.status().detail
            )));
        }
        if let Some(cfg) = self.cfg_for(adapter.name()) {
            ensure_allowed(cfg, adapter.name(), target)?;
        }
        adapter.send_message(target, text).await
    }

    /// Poll one bridge for new inbound messages. An unconfigured adapter
    /// returns an empty list (no network call).
    pub async fn poll(&self, bridge: &str) -> Result<Vec<BridgeMessage>> {
        let name = bridge.trim().to_ascii_lowercase();
        let adapter = self.get(&name).ok_or_else(|| {
            PorcupineError::Config(format!(
                "unknown bridge '{bridge}' (known: {})",
                BRIDGE_ORDER.join(", ")
            ))
        })?;
        if !adapter.is_configured() {
            return Ok(Vec::new());
        }
        adapter.poll().await
    }

    /// Start one polling task per configured bridge.
    ///
    /// Returns an empty vector when the master switch is off or nothing is
    /// configured (fail-closed: no background work, no network calls). Each
    /// task polls its adapter on the configured interval (default 5 s, override
    /// with `options["poll_interval_ms"]` / `options["poll_interval_secs"]`,
    /// clamped to 20 ms..1 h) and forwards every new message to `tx` as a
    /// [`BridgeInbound`]. Poll errors are logged with `tracing::warn` and never
    /// abort the loop; the `.1 = target` sender is `options["default_target"]`
    /// when set, otherwise the sender id.
    pub fn start_polling(
        self: &Arc<Self>,
        tx: UnboundedSender<BridgeInbound>,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        let mut handles = Vec::new();
        if !self.enabled {
            return handles;
        }
        for (adapter, cfg) in self.adapters() {
            if !adapter.is_configured() {
                continue;
            }
            let interval = poll_interval(&cfg.options, DEFAULT_POLL_INTERVAL);
            let default_target = cfg
                .options
                .get("default_target")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    if adapter.name() == "discord" {
                        allowlist(cfg).into_iter().next()
                    } else {
                        None
                    }
                });
            let prime_discord = adapter.name() == "discord"
                && cfg
                    .options
                    .get("replay_on_start")
                    .map(|v| v != "true")
                    .unwrap_or(true);
            let discord_ref = if prime_discord {
                Some(self.discord.clone())
            } else {
                None
            };
            let discord_gw = if adapter.name() == "discord" && self.discord.should_use_gateway() {
                Some(self.discord.clone())
            } else {
                None
            };
            if let Some(d) = discord_gw {
                let tx_gw = tx.clone();
                handles.push(tokio::spawn(async move {
                    d.prime_cursors().await;
                    d.run_gateway_loop(tx_gw).await;
                }));
                continue;
            }
            let tx = tx.clone();
            let name = adapter.name();
            handles.push(tokio::spawn(async move {
                if let Some(d) = discord_ref {
                    d.prime_cursors().await;
                }
                let mut ticker = tokio::time::interval(interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    ticker.tick().await;
                    match adapter.poll().await {
                        Ok(messages) => {
                            for msg in messages {
                                let target =
                                    default_target.clone().unwrap_or_else(|| msg.sender.clone());
                                let inbound = BridgeInbound {
                                    bridge: name.to_string(),
                                    sender: msg.sender,
                                    target,
                                    text: msg.text,
                                    message_id: Some(msg.id),
                                };
                                if tx.send(inbound).is_err() {
                                    tracing::debug!(
                                        bridge = name,
                                        "bridge inbound channel closed; stopping poll loop"
                                    );
                                    return;
                                }
                            }
                        }
                        Err(err) => {
                            tracing::warn!(bridge = name, error = %err, "bridge poll failed");
                        }
                    }
                }
            }));
        }
        handles
    }

    /// Shut every adapter down (marks them inactive; cursors are retained).
    pub async fn shutdown(&self) {
        for (adapter, _) in self.adapters() {
            adapter.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_fully_disabled() {
        let mgr = BridgeManager::from_config(&BridgesConfig::default());
        let statuses = mgr.statuses();
        assert_eq!(statuses.len(), 6);
        assert_eq!(
            statuses.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            BRIDGE_ORDER.to_vec()
        );
        assert!(statuses.iter().all(|s| !s.configured && !s.active));
        assert!(!mgr.any_configured());
        assert!(mgr.configured_names().is_empty());
        assert_eq!(mgr.list().len(), 6);
    }

    #[test]
    fn get_is_case_insensitive_and_rejects_unknown() {
        let mgr = BridgeManager::from_config(&BridgesConfig::default());
        assert!(mgr.get("Discord").is_some());
        assert!(mgr.get("nope").is_none());
    }

    #[test]
    fn tools_expose_stable_names() {
        let mgr = BridgeManager::from_config(&BridgesConfig::default());
        let names: Vec<String> = mgr.tools().iter().map(|t| t.definition().name).collect();
        assert_eq!(names, vec!["email", "x", "voice", "discord"]);
    }

    #[tokio::test]
    async fn send_rejects_unknown_and_disabled() {
        let mgr = BridgeManager::from_config(&BridgesConfig::default());
        let err = mgr.send("nope", "t", "x").await.unwrap_err();
        assert!(err.to_string().contains("unknown bridge"), "{err}");
        let err = mgr.send("discord", "t", "x").await.unwrap_err();
        assert!(err.to_string().contains("disabled"), "{err}");
    }

    #[tokio::test]
    async fn poll_of_unconfigured_bridge_is_empty() {
        let mgr = BridgeManager::from_config(&BridgesConfig::default());
        assert!(mgr.poll("discord").await.unwrap().is_empty());
        assert!(mgr.poll("nope").await.is_err());
    }

    #[tokio::test]
    async fn shutdown_is_idempotent() {
        let mgr = BridgeManager::from_config(&BridgesConfig::default());
        mgr.shutdown().await;
        mgr.shutdown().await;
    }

    #[test]
    fn start_polling_without_master_switch_returns_no_handles() {
        let mut cfg = BridgesConfig::default();
        cfg.discord.enabled = true;
        cfg.discord.token = Some("token-value".to_string());
        // master switch off -> fail-closed
        let mgr = Arc::new(BridgeManager::from_config(&cfg));
        assert!(mgr.any_configured());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(mgr.start_polling(tx).is_empty());
    }
}
