use crate::plan::PlanRecord;
use crate::PorcupineError;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolRisk {
    ReadOnly,
    Mutating,
    Dangerous,
}

impl ToolRisk {
    pub fn is_read_only(&self) -> bool {
        matches!(self, ToolRisk::ReadOnly)
    }
}

/// JSON-schema tool definition sent to providers and the capability catalog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    #[serde(default = "default_mutating")]
    pub risk: ToolRisk,
    #[serde(default)]
    pub category: String,
}

fn default_mutating() -> ToolRisk {
    ToolRisk::Mutating
}

/// An image attachment returned by a tool (e.g. `read` on a PNG/JPEG/GIF/WebP,
/// or a screenshot tool). The runtime delivers these to the model only when
/// `Model::supports_images()` is true.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolImage {
    pub mime_type: String,
    /// Base64-encoded image bytes (no `data:` URI prefix).
    pub data: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Result of a tool invocation. `plan` carries the updated plan when the
/// `plan` tool ran so the agent can broadcast it to the TUI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ToolImage>,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            metadata: None,
            plan: None,
            images: Vec::new(),
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            metadata: None,
            plan: None,
            images: Vec::new(),
        }
    }

    pub fn with_metadata(mut self, metadata: serde_json::Value) -> Self {
        self.metadata = Some(metadata);
        self
    }

    pub fn with_plan(mut self, plan: PlanRecord) -> Self {
        self.plan = Some(plan);
        self
    }

    pub fn with_image(
        mut self,
        mime_type: impl Into<String>,
        data: impl Into<String>,
        label: Option<String>,
    ) -> Self {
        self.images.push(ToolImage {
            mime_type: mime_type.into(),
            data: data.into(),
            label,
        });
        self
    }
}

/// Request passed to the approval callback for confirmation-gated operations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub tool: String,
    pub summary: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default)]
    pub risk: Option<ToolRisk>,
    #[serde(default)]
    pub kind: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    ApproveAlways,
    Deny,
}

/// Confirmation callback (TUI prompt, RPC, or auto policy).
#[async_trait]
pub trait ApprovalCallback: Send + Sync {
    async fn request_approval(&self, request: ApprovalRequest) -> ApprovalDecision;
}

/// Per-invocation context for tools.
#[derive(Clone)]
pub struct ToolContext {
    pub session_id: String,
    pub cwd: PathBuf,
    /// Porcupine-rs state directory (literature.jsonl, experiments.jsonl...).
    pub home_dir: PathBuf,
    pub mode: crate::config::InteractionMode,
    pub cancel: CancellationToken,
    pub approval: Option<Arc<dyn ApprovalCallback>>,
    pub use_sandbox: bool,
    /// 0 = main agent, >0 = subagent depth.
    pub depth: usize,
}

impl ToolContext {
    pub fn new(session_id: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            session_id: session_id.into(),
            cwd: cwd.into(),
            home_dir: crate::Config::resolve_home_dir(),
            mode: crate::InteractionMode::Normal,
            cancel: CancellationToken::new(),
            approval: None,
            use_sandbox: false,
            depth: 0,
        }
    }

    pub fn with_mode(mut self, mode: crate::InteractionMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn with_home_dir(mut self, home_dir: impl Into<PathBuf>) -> Self {
        self.home_dir = home_dir.into();
        self
    }

    pub fn with_approval(mut self, approval: Arc<dyn ApprovalCallback>) -> Self {
        self.approval = Some(approval);
        self
    }

    pub fn with_sandbox(mut self, use_sandbox: bool) -> Self {
        self.use_sandbox = use_sandbox;
        self
    }

    pub fn with_depth(mut self, depth: usize) -> Self {
        self.depth = depth;
        self
    }

    /// True when cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

/// A structured question asked by the `ask_question` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskQuestionRequest {
    /// The question text shown to the user.
    pub question: String,
    /// Optional numbered choices. Empty = free-text only.
    #[serde(default)]
    pub options: Vec<String>,
    /// Whether the user may type a free-text answer in addition to the options.
    #[serde(default = "default_allow_free_text")]
    pub allow_free_text: bool,
}

fn default_allow_free_text() -> bool {
    true
}

/// Interactive callback used by the `ask_question` tool to prompt the user.
///
/// Returns `Ok(Some(answer))` when the user answered, `Ok(None)` when the
/// question was cancelled or no interactive UI is attached (headless mode).
#[async_trait]
pub trait AskQuestionCallback: Send + Sync {
    async fn ask(
        &self,
        request: AskQuestionRequest,
    ) -> std::result::Result<Option<String>, PorcupineError>;
}

/// The single tool interface implemented by every tool in `porcupine-tools`.
#[async_trait]
pub trait ToolTrait: Send + Sync {
    fn definition(&self) -> ToolDefinition;

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, PorcupineError>;

    fn read_only(&self) -> bool {
        self.definition().risk.is_read_only()
    }

    /// Snapshot of live plan state (only the `plan` tool returns Some).
    fn plan_snapshot(&self) -> Option<PlanRecord> {
        None
    }
}
