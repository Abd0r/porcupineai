use serde::{Deserialize, Serialize};

/// Unified error type for the whole workspace.
#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PorcupineError {
    #[error("configuration error: {0}")]
    Config(String),
    #[error("io error: {0}")]
    Io(String),
    #[error("json error: {0}")]
    Json(String),
    #[error("auth error: {0}")]
    Auth(String),
    #[error("provider error ({provider}, status {status:?}): {message}")]
    Provider {
        provider: String,
        message: String,
        status: Option<u16>,
        retryable: bool,
    },
    #[error("tool error ({tool}): {message}")]
    Tool { tool: String, message: String },
    #[error("tool not found: {0}")]
    ToolNotFound(String),
    #[error("unsupported tool arguments for {tool}: {message}")]
    ToolArgs { tool: String, message: String },
    #[error("session error: {0}")]
    Session(String),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("sandbox error: {0}")]
    Sandbox(String),
    #[error("approval denied: {0}")]
    ApprovalDenied(String),
    #[error("cancelled")]
    Cancelled,
    #[error("timeout: {0}")]
    Timeout(String),
    #[error("plan error: {0}")]
    Plan(String),
    #[error("subagent error: {0}")]
    Subagent(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("{0}")]
    Other(String),
}

impl PorcupineError {
    pub fn provider(
        provider: impl Into<String>,
        status: Option<u16>,
        message: impl Into<String>,
    ) -> Self {
        let retryable = matches!(status, Some(408 | 409 | 429 | 500 | 502 | 503 | 504 | 529));
        PorcupineError::provider_retryable(provider, status, message, retryable)
    }

    pub fn provider_retryable(
        provider: impl Into<String>,
        status: Option<u16>,
        message: impl Into<String>,
        retryable: bool,
    ) -> Self {
        PorcupineError::Provider {
            provider: provider.into(),
            message: message.into(),
            status,
            retryable,
        }
    }

    pub fn tool(tool: impl Into<String>, message: impl Into<String>) -> Self {
        PorcupineError::Tool {
            tool: tool.into(),
            message: message.into(),
        }
    }

    pub fn tool_args(tool: impl Into<String>, message: impl Into<String>) -> Self {
        PorcupineError::ToolArgs {
            tool: tool.into(),
            message: message.into(),
        }
    }

    /// True when retrying the same request may succeed.
    pub fn is_retryable(&self) -> bool {
        match self {
            PorcupineError::Provider { retryable, .. } => *retryable,
            PorcupineError::Network(_) | PorcupineError::Timeout(_) => true,
            _ => false,
        }
    }

    /// Short machine-readable code for RPC/UI.
    pub fn code(&self) -> &'static str {
        match self {
            PorcupineError::Config(_) => "config",
            PorcupineError::Io(_) => "io",
            PorcupineError::Json(_) => "json",
            PorcupineError::Auth(_) => "auth",
            PorcupineError::Provider { .. } => "provider",
            PorcupineError::Tool { .. } | PorcupineError::ToolArgs { .. } => "tool",
            PorcupineError::ToolNotFound(_) => "tool_not_found",
            PorcupineError::Session(_) => "session",
            PorcupineError::Storage(_) => "storage",
            PorcupineError::Sandbox(_) => "sandbox",
            PorcupineError::ApprovalDenied(_) => "approval_denied",
            PorcupineError::Cancelled => "cancelled",
            PorcupineError::Timeout(_) => "timeout",
            PorcupineError::Plan(_) => "plan",
            PorcupineError::Subagent(_) => "subagent",
            PorcupineError::Protocol(_) => "protocol",
            PorcupineError::Network(_) => "network",
            PorcupineError::NotFound(_) => "not_found",
            PorcupineError::Other(_) => "other",
        }
    }
}

impl From<std::io::Error> for PorcupineError {
    fn from(e: std::io::Error) -> Self {
        PorcupineError::Io(e.to_string())
    }
}

impl From<serde_json::Error> for PorcupineError {
    fn from(e: serde_json::Error) -> Self {
        PorcupineError::Json(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, PorcupineError>;
