//! Async agent runtime for `porcupine-rs`.
//!
//! `porcupine-agent` owns the streaming turn loop, tool orchestration,
//! transcript compaction and the subagent worker pool. It is deliberately
//! transport agnostic: every observable step is broadcast as an
//! [`AgentEvent`] so the TUI, the HTTP/WS server and the RPC layer can all
//! subscribe to the same stream.
//!
//! Context documents (`AGENTS.md`, `PERSONALITY.md`, `PROMPT.md`) and on-disk
//! `SKILL.md` skills are loaded by [`resources`] and folded into the runtime's
//! system prompt via [`AgentRuntime::set_resources`].

pub mod adaptive;
pub mod auto_gate;
pub mod compaction;
pub mod config;
pub mod distiller;
pub mod extensions;
pub mod learning;
pub mod profiles;
pub mod resilience;
pub mod resources;
pub mod runtime;
pub mod subagent;
pub mod task_runner;

pub use auto_gate::{LlmAutoGate, AUTO_MODE_AUTONOMY_DIRECTIVE};
pub use config::{AgentConfig, AgentDeps, TurnOutcome};
pub use distiller::{distill_session_learnings, DistillReport};
pub use resources::{
    is_workspace_trusted, load_resources, load_resources_from, LoadedResources, ResourceOrigin,
    Skill,
};
pub use runtime::{AgentRuntime, CompactOutcome, TokenDiagnostics};
pub use subagent::SubagentTool;
pub use subagent::MAX_SUBAGENT_DEPTH;
pub use task_runner::{RuntimeTaskRunner, DEFAULT_TASK_TIMEOUT};
