use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl SubagentStatus {
    pub fn glyph(&self) -> &'static str {
        match self {
            SubagentStatus::Queued => "○",
            SubagentStatus::Running => "▸",
            SubagentStatus::Done => "✓",
            SubagentStatus::Failed => "✗",
            SubagentStatus::Cancelled => "–",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            SubagentStatus::Queued => "queued",
            SubagentStatus::Running => "running",
            SubagentStatus::Done => "done",
            SubagentStatus::Failed => "failed",
            SubagentStatus::Cancelled => "cancelled",
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self, SubagentStatus::Queued | SubagentStatus::Running)
    }

    pub fn is_terminal(&self) -> bool {
        !self.is_active()
    }
}

/// Live status of one subagent worker, surfaced in the cockpit panel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentRunInfo {
    pub id: String,
    pub name: String,
    pub task: String,
    pub status: SubagentStatus,
    #[serde(default)]
    pub steps: u32,
    #[serde(default)]
    pub last_tool: Option<String>,
    #[serde(default)]
    pub phase: String,
    #[serde(default = "Utc::now")]
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub result_preview: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

impl SubagentRunInfo {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        task: impl Into<String>,
        parent_session_id: Option<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            task: task.into(),
            status: SubagentStatus::Queued,
            steps: 0,
            last_tool: None,
            phase: "queued".to_string(),
            started_at: Utc::now(),
            finished_at: None,
            parent_session_id,
            result_preview: None,
            error: None,
        }
    }
}
