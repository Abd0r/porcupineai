//! Configuration and dependency types for the agent runtime.

use porcupine_core::{
    ApprovalCallback, Config, InteractionMode, Model, Provider, Result, ThinkingLevel, Usage,
};
use porcupine_sandbox::PolicyEngine;
use porcupine_storage::SessionStore;
use porcupine_tools::ToolRegistry;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

/// Default cap on model iterations per turn (`0` = unlimited).
pub const DEFAULT_MAX_STEPS: usize = 0;
/// Default number of concurrent subagent workers.
pub const DEFAULT_SUBAGENT_CONCURRENCY: usize = 3;
/// Default fraction of the context window that triggers strong compaction.
pub const DEFAULT_AUTO_COMPACT_THRESHOLD: f32 = 0.85;

/// Fully resolved configuration for one [`crate::AgentRuntime`].
#[derive(Clone)]
pub struct AgentConfig {
    pub session_id: String,
    pub model: Model,
    pub cwd: PathBuf,
    pub system_prompt: Option<String>,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f32>,
    pub thinking_level: ThinkingLevel,
    pub mode: InteractionMode,
    pub max_steps: usize,
    pub max_subagent_concurrency: usize,
    pub auto_compact_threshold: f32,
    pub no_session: bool,
    pub session_title: Option<String>,
}

impl AgentConfig {
    /// Build a runtime config from the user-facing [`Config`].
    pub fn from_config(cfg: &Config, model: Model, session_id: String) -> Self {
        Self {
            session_id,
            model,
            cwd: cfg.cwd.clone(),
            system_prompt: cfg.system_prompt.clone(),
            max_tokens: cfg.max_tokens,
            temperature: cfg.temperature,
            thinking_level: cfg.thinking_level,
            mode: cfg.mode,
            max_steps: cfg.max_agent_steps,
            max_subagent_concurrency: if cfg.subagent_concurrency == 0 {
                DEFAULT_SUBAGENT_CONCURRENCY
            } else {
                cfg.subagent_concurrency
            },
            auto_compact_threshold: if cfg.auto_compact_threshold > 0.0
                && cfg.auto_compact_threshold <= 1.0
            {
                cfg.auto_compact_threshold
            } else {
                DEFAULT_AUTO_COMPACT_THRESHOLD
            },
            no_session: cfg.no_session,
            session_title: None,
        }
    }

    /// Apply the always-on identity files (`AGENTS.md`, `PERSONALITY.md`,
    /// `PROMPT.md`) from `home_dir` into [`AgentConfig::system_prompt`].
    ///
    /// Existing extra instructions are kept after the loaded files.
    pub fn with_identity_from(&self, home_dir: &std::path::Path) -> Self {
        let mut this = self.clone();
        let cfg = Config {
            home_dir: home_dir.to_path_buf(),
            cwd: this.cwd.clone(),
            ..Config::default()
        };
        let loaded = crate::resources::load_resources(&cfg, &this.cwd);
        let identity: String = loaded
            .docs
            .iter()
            .filter(|d| d.origin == crate::resources::ResourceOrigin::Global)
            .map(|d| d.content.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if identity.is_empty() {
            return this;
        }
        this.system_prompt = Some(match this.system_prompt.take() {
            Some(extra) if !extra.trim().is_empty() => {
                format!("{identity}\n\n## Additional instructions\n{}", extra.trim())
            }
            _ => identity,
        });
        this
    }
}

/// Everything the runtime needs from the outside world.
pub struct AgentDeps {
    pub provider: Arc<dyn Provider>,
    pub store: Option<Arc<SessionStore>>,
    pub registry: ToolRegistry,
    pub policy: Arc<PolicyEngine>,
    pub approval: Option<Arc<dyn ApprovalCallback>>,
    pub sandbox: bool,
}

impl AgentDeps {
    /// Minimal dependency set with a fresh in-memory registry and `Normal`
    /// policy. Handy for embedding and tests.
    pub fn minimal(provider: Arc<dyn Provider>) -> Self {
        Self {
            provider,
            store: None,
            registry: ToolRegistry::new(),
            policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
            approval: None,
            sandbox: false,
        }
    }
}

/// Result of a single [`crate::AgentRuntime::run_turn`] call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnOutcome {
    pub text: String,
    pub stop_reason: String,
    pub usage: Usage,
    pub cost_usd: f64,
    pub steps: usize,
    pub tool_calls: usize,
    pub cancelled: bool,
}

impl TurnOutcome {
    /// Convenience constructor used by the runtime for cancelled turns.
    pub fn cancelled(
        usage: Usage,
        cost_usd: f64,
        steps: usize,
        tool_calls: usize,
        text: String,
    ) -> Self {
        Self {
            text,
            stop_reason: "cancelled".to_string(),
            usage,
            cost_usd,
            steps,
            tool_calls,
            cancelled: true,
        }
    }
}

/// Validate an [`AgentConfig`] before a runtime is built.
pub fn validate_config(config: &AgentConfig) -> Result<()> {
    if config.session_id.trim().is_empty() {
        return Err(porcupine_core::PorcupineError::Config(
            "session_id must not be empty".to_string(),
        ));
    }
    if config.model.id.trim().is_empty() {
        return Err(porcupine_core::PorcupineError::Config(
            "model id must not be empty".to_string(),
        ));
    }
    Ok(())
}
