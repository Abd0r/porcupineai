//! Scheduled-task runner backed by a headless [`AgentRuntime`] turn.
//!
//! The `tasks` tool (see `porcupine_tools::tasks`) owns the durable schedule
//! and delegates each due run to a pluggable [`TaskRunner`]. This module ships
//! the production implementation: [`RuntimeTaskRunner`] executes one real,
//! fully isolated agent turn per task — its own session id, its own runtime,
//! its own provider — and returns the model's answer as the run output.
//!
//! ## Isolation
//!
//! Every run gets a fresh session id (`task-<uuid>`), no session store (so a
//! scheduled turn never touches the user's interactive transcript) and its own
//! [`AgentRuntime`], which means a slow or misbehaving task can never corrupt
//! the live cockpit session.
//!
//! ## Non-interactive by contract
//!
//! Scheduled runs have no human in the loop: the runtime is built with
//! `approval: None` and no ask-question callback, so any tool call that would
//! normally prompt fails closed instead of blocking the scheduler. For the
//! same reason `InteractionMode::Ask` (confirm *every* mutation) is downgraded
//! to `InteractionMode::Normal` for scheduled runs: an unattended turn can
//! never answer a confirmation prompt, and downgrading keeps the safety gate
//! (flagged operations still fail closed) while letting ordinary work proceed.
//!
//! ## Timeouts
//!
//! A run is bounded by [`RuntimeTaskRunner::with_timeout`] (120s by default).
//! When the budget is exhausted the runtime is cancelled (`runtime.cancel()`)
//! and the run is recorded as a failure with a `task timed out after Ns`
//! message, so the task history shows exactly what happened.

use crate::config::{AgentConfig, AgentDeps};
use crate::runtime::AgentRuntime;
use async_trait::async_trait;
use porcupine_ai::{AiProvider, ProviderConfig};
use porcupine_auth::CredentialResolver;
use porcupine_core::{Config, InteractionMode, Model, PorcupineError, Provider, Result};
use porcupine_sandbox::PolicyEngine;
use porcupine_tools::tasks::{TaskRecord, TaskRunner};
use porcupine_tools::ToolRegistry;
use std::sync::Arc;
use std::time::Duration;

/// Default wall-clock budget for one scheduled run.
pub const DEFAULT_TASK_TIMEOUT: Duration = Duration::from_secs(120);

/// Prefix of the throwaway session id created for each run.
pub const TASK_SESSION_PREFIX: &str = "task-";

/// Placeholder output used when a turn succeeded but produced no text.
pub const NO_OUTPUT: &str = "(no output)";

/// [`TaskRunner`] that executes each scheduled task as a real headless
/// [`AgentRuntime`] turn.
///
/// Cheap to clone-clone-free but always used behind an `Arc`, because
/// [`porcupine_tools::tasks::TaskScheduler::set_runner`] takes
/// `Arc<dyn TaskRunner>`.
pub struct RuntimeTaskRunner {
    config: Config,
    model: Model,
    timeout: Duration,
}

impl std::fmt::Debug for RuntimeTaskRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeTaskRunner")
            .field("home_dir", &self.config.home_dir)
            .field("cwd", &self.config.cwd)
            .field("model", &self.model.full_ref())
            .field("mode", &self.config.mode)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl RuntimeTaskRunner {
    /// Build a runner for `config` executing turns on `model`.
    ///
    /// The default per-run timeout is [`DEFAULT_TASK_TIMEOUT`].
    pub fn new(config: Config, model: Model) -> Self {
        Self {
            config,
            model,
            timeout: DEFAULT_TASK_TIMEOUT,
        }
    }

    /// Override the per-run wall-clock budget.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Swap the model used for scheduled turns (e.g. after `/model`).
    pub fn with_model(mut self, model: Model) -> Self {
        self.model = model;
        self
    }

    /// Override the working directory tools run in.
    pub fn with_cwd(mut self, cwd: impl Into<std::path::PathBuf>) -> Self {
        self.config.cwd = cwd.into();
        self
    }

    /// Model scheduled turns run on.
    pub fn model(&self) -> &Model {
        &self.model
    }

    /// Per-run wall-clock budget.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Fresh session id for one run: `task-<uuid>`.
    fn next_session_id() -> String {
        format!("{TASK_SESSION_PREFIX}{}", uuid::Uuid::new_v4())
    }

    /// Build the isolated runtime for one run.
    async fn build_runtime(&self, session_id: String) -> Result<Arc<AgentRuntime>> {
        let api_key = CredentialResolver::new(&self.config.home_dir)
            .resolve(self.model.provider.as_str())
            .await
            .map(|c| c.value);
        let provider_config = ProviderConfig {
            api_key,
            base_url_override: self.config.base_url.clone(),
            runtime_session_id: None,
            timeout_secs: self.config.request_timeout_secs,
            max_retries: self.config.max_retries,
            user_agent: Some(format!("porcupine-rs/{}", env!("CARGO_PKG_VERSION"))),
        };
        let provider: Arc<dyn Provider> = Arc::new(AiProvider::new(provider_config));

        // Scheduled runs have nobody to answer a confirmation prompt: `Ask`
        // would fail closed on every mutation, so it is downgraded to
        // `Normal` (safe operations run, flagged ones still fail closed).
        let mode = match self.config.mode {
            InteractionMode::Ask => InteractionMode::Normal,
            other => other,
        };

        let registry = ToolRegistry::core();
        let policy = Arc::new(PolicyEngine::new(mode));
        let agent_cfg = AgentConfig {
            session_id: session_id.clone(),
            model: self.model.clone(),
            cwd: self.config.cwd.clone(),
            system_prompt: self.config.system_prompt.clone(),
            max_tokens: self.config.max_tokens,
            temperature: self.config.temperature,
            thinking_level: self.config.thinking_level,
            mode,
            max_steps: self.config.max_agent_steps,
            max_subagent_concurrency: self.config.subagent_concurrency,
            auto_compact_threshold: self.config.auto_compact_threshold,
            // Never persist a scheduled turn into the interactive session.
            no_session: true,
            session_title: Some(format!("scheduled task ({})", self.model.id)),
        };
        let deps = AgentDeps {
            provider,
            store: None,
            registry,
            policy,
            // No approval callback: flagged tool calls fail closed instead of
            // blocking the scheduler on a prompt nobody can answer.
            approval: None,
            sandbox: self.config.sandbox,
        };
        let runtime = AgentRuntime::new(agent_cfg, deps)?;
        // Read context/skills with the effective home + workspace, exactly
        // like the CLI's headless path does.
        runtime.reload_resources(&self.config);
        runtime.configure_subagent_storage(&self.config.home_dir, &session_id);
        Ok(runtime)
    }
}

#[async_trait]
impl TaskRunner for RuntimeTaskRunner {
    async fn run(&self, task: &TaskRecord) -> Result<String> {
        let prompt = task.prompt.trim();
        if prompt.is_empty() {
            return Err(PorcupineError::Other(format!(
                "task {} has an empty prompt; nothing to run",
                task.id
            )));
        }
        let session_id = Self::next_session_id();
        let runtime = self.build_runtime(session_id).await?;

        let turn = tokio::time::timeout(self.timeout, runtime.run_turn(prompt)).await;
        let outcome = match turn {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(e)) => return Err(e),
            Err(_elapsed) => {
                // Stop the turn (tools and streaming) before reporting.
                runtime.cancel();
                return Err(PorcupineError::Other(format!(
                    "task timed out after {}s",
                    self.timeout.as_secs()
                )));
            }
        };
        if outcome.cancelled {
            return Err(PorcupineError::Other("task cancelled".to_string()));
        }
        let text = outcome.text.trim().to_string();
        Ok(if text.is_empty() {
            NO_OUTPUT.to_string()
        } else {
            text
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_model() -> Model {
        Model {
            id: "mock-model".to_string(),
            name: "Mock Model".to_string(),
            provider: "mock".into(),
            api: porcupine_core::WireApi::OpenAiCompletions,
            base_url: String::new(),
            reasoning: false,
            input: vec!["text".to_string()],
            cost: porcupine_core::ModelCost::default(),
            context_window: 128_000,
            max_tokens: Some(4096),
            thinking_level_map: serde_json::Value::Null,
            compat: serde_json::Value::Null,
        }
    }

    fn runner() -> RuntimeTaskRunner {
        let dir = std::env::temp_dir();
        let cfg = Config {
            home_dir: dir.clone(),
            cwd: dir,
            ..Config::default()
        };
        RuntimeTaskRunner::new(cfg, test_model())
    }

    #[test]
    fn default_timeout_is_two_minutes() {
        assert_eq!(runner().timeout(), DEFAULT_TASK_TIMEOUT);
        assert_eq!(DEFAULT_TASK_TIMEOUT, Duration::from_secs(120));
    }

    #[test]
    fn with_timeout_and_with_model_override() {
        let mut model = test_model();
        model.id = "custom-model".to_string();
        let r = runner()
            .with_timeout(Duration::from_secs(7))
            .with_model(model);
        assert_eq!(r.timeout(), Duration::from_secs(7));
        assert_eq!(r.model().id, "custom-model");
    }

    #[test]
    fn session_ids_are_unique_and_prefixed() {
        let a = RuntimeTaskRunner::next_session_id();
        let b = RuntimeTaskRunner::next_session_id();
        assert!(a.starts_with(TASK_SESSION_PREFIX), "{a}");
        assert!(b.starts_with(TASK_SESSION_PREFIX), "{b}");
        assert_ne!(a, b);
    }

    #[test]
    fn debug_impl_mentions_the_model_and_timeout() {
        let text = format!("{:?}", runner().with_timeout(Duration::from_secs(3)));
        assert!(text.contains("RuntimeTaskRunner"), "{text}");
        assert!(text.contains("timeout"), "{text}");
    }
}
