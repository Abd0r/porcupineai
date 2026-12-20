use crate::message::Message;
use crate::plan::PlanRecord;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Session metadata (the root of a message tree).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub head_entry_id: Option<i64>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub branch_point_entry_id: Option<i64>,
}

/// Kind of tree entry stored in a session branch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionEntryKind {
    Message {
        message: Message,
    },
    Plan {
        plan: PlanRecord,
    },
    Compaction {
        summary: String,
        #[serde(default)]
        through_entry_id: Option<i64>,
        #[serde(default)]
        tokens_before: Option<u64>,
        #[serde(default)]
        tokens_after: Option<u64>,
    },
    Custom {
        name: String,
        value: serde_json::Value,
    },
}

/// One node in a session's parent-linked message tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEntry {
    /// Monotonic row id (0 when not yet persisted).
    #[serde(default)]
    pub id: i64,
    pub session_id: String,
    #[serde(default)]
    pub parent_id: Option<i64>,
    #[serde(flatten)]
    pub kind: SessionEntryKind,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub token_estimate: Option<u64>,
}

impl SessionEntry {
    pub fn message(&self) -> Option<&Message> {
        match &self.kind {
            SessionEntryKind::Message { message } => Some(message),
            _ => None,
        }
    }

    pub fn plan(&self) -> Option<&PlanRecord> {
        match &self.kind {
            SessionEntryKind::Plan { plan } => Some(plan),
            _ => None,
        }
    }
}
