//! Public bridge vocabulary: status snapshots, inbound/outbound message types
//! and the `Bridge` trait every adapter implements.

use chrono::{DateTime, Utc};
use porcupine_core::Result;
use serde::{Deserialize, Serialize};

/// Status snapshot for one bridge (never contains secrets).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeStatus {
    pub name: String,
    pub configured: bool,
    pub active: bool,
    pub detail: String,
}

/// Inbound message handed to the agent loop by the polling tasks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeInbound {
    pub bridge: String,
    pub sender: String,
    pub target: String,
    pub text: String,
    #[serde(default)]
    pub message_id: Option<String>,
}

/// One inbound message returned by `Bridge::poll`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeMessage {
    pub id: String,
    pub sender: String,
    pub text: String,
    pub timestamp: Option<DateTime<Utc>>,
}

#[async_trait::async_trait]
pub trait Bridge: Send + Sync {
    /// Stable adapter name ("discord", "telegram", ...).
    fn name(&self) -> &'static str;

    /// True when the adapter holds everything it needs to talk to its service.
    fn is_configured(&self) -> bool;

    /// Secret-free status snapshot.
    fn status(&self) -> BridgeStatus;

    /// Deliver `text` to `target`; returns a delivery id / ack string.
    async fn send_message(&self, target: &str, text: &str) -> Result<String>;

    /// New inbound messages since the previous poll.
    async fn poll(&self) -> Result<Vec<BridgeMessage>>;

    /// Release resources. Adapters are stateless HTTP clients, so this only
    /// marks the adapter as shut down (queued cursors are kept).
    async fn shutdown(&self);
}
