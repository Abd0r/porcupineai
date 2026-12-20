use crate::message::Message;
use crate::plan::PlanRecord;
use crate::stream::{StreamEvent, Usage};
use crate::subagent::SubagentRunInfo;
use serde::{Deserialize, Serialize};

/// Events broadcast by the agent runtime to the TUI, HTTP/WS server and RPC.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    TurnStarted {
        turn_id: String,
        session_id: String,
    },
    Stream(StreamEvent),
    Message {
        message: Message,
    },
    ToolStarted {
        call_id: String,
        name: String,
        arguments_preview: String,
    },
    ToolFinished {
        call_id: String,
        name: String,
        is_error: bool,
        output_preview: String,
        duration_ms: u64,
    },
    PlanUpdated {
        plan: PlanRecord,
    },
    SubagentUpdated {
        run: SubagentRunInfo,
    },
    SubagentsUpdated {
        runs: Vec<SubagentRunInfo>,
    },
    UsageUpdated {
        usage: Usage,
        cost_usd: f64,
        model: String,
    },
    Compaction {
        summary: String,
        pruned_entries: usize,
        tokens_before: u64,
        tokens_after: u64,
    },
    TurnFinished {
        turn_id: String,
        session_id: String,
        text: String,
        stop_reason: String,
        usage: Usage,
        cost_usd: f64,
    },
    Error {
        message: String,
        fatal: bool,
    },
    Cancelled {
        turn_id: String,
    },
    /// Open a full-screen rendered markdown document in the TUI/Web viewer
    /// (mirrors TS `ShowMarkdownDetails.markdownViewer`).
    MarkdownViewer {
        title: String,
        content: String,
        path: Option<String>,
    },
    Info {
        message: String,
    },
}
