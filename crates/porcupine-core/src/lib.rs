//! Frozen shared domain contract for `porcupine-rs`.
//!
//! Every crate in the workspace depends on this crate. No worker crate may
//! duplicate or redefine these types. Types here are serializable because the
//! storage layer, TUI, HTTP/WS server and session JSONL all share this schema.

pub mod config;
pub mod error;
pub mod event;
pub mod message;
pub mod model;
pub mod plan;
pub mod provider;
pub mod session;
pub mod stream;
pub mod subagent;
pub mod tool;

pub use config::{
    AgentProfile, BridgeConfig, BridgesConfig, Config, ExtensionsConfig, HudMode, InteractionMode,
    LspConfig, McpServerConfig, McpServerTransport, ProactivityConfig,
};
pub use error::{PorcupineError, Result};
pub use event::AgentEvent;
pub use message::{ContentBlock, Message, Role};
pub use model::{Model, ModelCost, ProviderId, ThinkingLevel, WireApi};
pub use plan::{PlanRecord, PlanStep, PlanStepStatus};
pub use provider::{collect_stream, CollectedStream, CompletionRequest, Provider};
pub use session::{SessionEntry, SessionEntryKind, SessionInfo};
pub use stream::{StreamEvent, Usage};
pub use subagent::{SubagentRunInfo, SubagentStatus};
pub use tool::{
    ApprovalCallback, ApprovalDecision, ApprovalRequest, AskQuestionCallback, AskQuestionRequest,
    ToolContext, ToolDefinition, ToolImage, ToolOutput, ToolRisk, ToolTrait,
};

/// Version of the frozen core contract. Bump only with a migration note.
pub const CONTRACT_VERSION: &str = "1.0.0";

/// Application identifier used in headers and on disk.
pub const APP_ID: &str = "porcupine-rs";

/// Default per-request max output tokens when a model does not specify one.
pub const DEFAULT_MAX_TOKENS: u64 = 8192;
