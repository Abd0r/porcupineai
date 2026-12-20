//! Ecosystem bridges: config-driven, fail-closed adapters for Discord,
//! Telegram, iMessage, Email, X (Twitter) and Voice, plus the `email`, `x` and
//! `voice` agent tools.
//!
//! Design rules:
//! - Everything is driven by `porcupine_core::BridgesConfig` — nothing is
//!   enabled by default, and a missing token/URL makes the adapter report
//!   `configured = false` instead of attempting a network call.
//! - Every REST adapter takes its base URL from `BridgeConfig::base_url`
//!   (or `options["base_url"]`), so tests and self-hosted gateways can point
//!   at a local mock server.
//! - Secrets are never logged, never echoed in `BridgeStatus`, and are redacted
//!   from error strings.
//! - `BridgeConfig::allow` (plus `options["allow"]`) is a hard allowlist: when
//!   it is non-empty, sending to any target outside it is an error.
//!
//! Typical wiring:
//! ```no_run
//! use porcupine_server::bridges::BridgeManager;
//! use porcupine_core::BridgesConfig;
//! use std::sync::Arc;
//!
//! # async fn demo() {
//! let cfg = BridgesConfig::default();
//! let manager = Arc::new(BridgeManager::from_config(&cfg));
//! for status in manager.statuses() {
//!     println!("{} configured={} {}", status.name, status.configured, status.detail);
//! }
//! let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
//! let handles = manager.start_polling(tx);
//! while let Some(inbound) = rx.recv().await {
//!     println!("{}: {}", inbound.bridge, inbound.text);
//! }
//! for handle in handles {
//!     handle.abort();
//! }
//! manager.shutdown().await;
//! # }
//! ```

pub mod common;
mod discord;
mod email;
mod imessage;
mod manager;
mod telegram;
mod tools;
mod types;
mod voice;
mod x;

pub use common::{
    allowlist, base_url, ensure_allowed, http_client, option, option_list, poll_interval, redact,
    resolve_token,
};
pub use discord::DiscordBridge;
pub use email::EmailBridge;
pub use imessage::{applescript_escape, build_send_script, IMessageBridge};
pub use manager::{BridgeManager, BRIDGE_ORDER};
pub use telegram::TelegramBridge;
pub use tools::{EmailTool, VoiceTool, XTool};
pub use types::{Bridge, BridgeInbound, BridgeMessage, BridgeStatus};
pub use voice::VoiceBridge;
pub use x::{XBridge, XPost};
