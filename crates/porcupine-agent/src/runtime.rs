//! The streaming agent runtime: turn loop, tool orchestration, compaction and
//! the subagent worker pool.

use crate::adaptive;
use crate::compaction;
use crate::config::{validate_config, AgentConfig, AgentDeps, TurnOutcome};
use crate::resilience;
use crate::resources::{load_resources, LoadedResources};
use crate::subagent::{SubagentRecord, SubagentShared, SubagentTool};
use parking_lot::{Mutex, RwLock};
use porcupine_core::{
    AgentEvent, AgentProfile, ApprovalCallback, CompletionRequest, ContentBlock, InteractionMode, Message, Model,
    PlanRecord, Provider, Result, Role, StreamEvent, SubagentRunInfo, ThinkingLevel, ToolContext,
    ToolOutput, Usage,
};
use porcupine_sandbox::PolicyEngine;
use porcupine_storage::SessionStore;
use porcupine_tools::ToolRegistry;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// Broadcast channel capacity for [`AgentEvent`] and subagent run updates.
pub const EVENT_CHANNEL_CAPACITY: usize = 2048;
/// Hard cap on follow-up cycles processed inside one `run_turn` call.
pub const MAX_FOLLOW_UPS: usize = 8;
/// Maximum characters kept verbatim for a single tool result inside the live
/// transcript (~2k tokens). Larger outputs are head+tail truncated **once at
/// ingestion** (preserving the KV prefix cache) and saved to disk so the agent
/// can inspect specific ranges with `read` (`offset`/`limit`).
const MAX_TOOL_RESULT_CHARS: usize = 8_000;
const TOOL_RESULT_HEAD_CHARS: usize = 5_500;
const TOOL_RESULT_TAIL_CHARS: usize = 2_500;
/// Default hard ceiling on auto-compaction trigger so 1M-window models (e.g. DeepSeek V4.1)
/// compact cleanly around ~100k tokens instead of re-sending 250k–850k tokens per step.
/// Configurable via `Config::auto_compact_max_tokens` (`0` = pure % of context window).
const DEFAULT_AUTO_COMPACT_MAX_TOKENS: u64 = 100_000;
/// Hysteresis target ratio once compaction triggers: aim to shrink below 60% of the
/// effective limit so the next 20–40 steps stay append-only with high KV cache hits.
const COMPACT_HYSTERESIS_RATIO: f64 = 0.60;
/// Timeout for the lightweight LLM checkpoint summarization call.
const CHECKPOINT_SUMMARY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

fn cap_tool_output(home_dir: &std::path::Path, call_id: &str, raw: &str) -> String {
    // Byte-length fast path: UTF-8 char count is always <= byte length.
    if raw.len() <= MAX_TOOL_RESULT_CHARS {
        return raw.to_string();
    }
    let total_chars = raw.chars().count();
    if total_chars <= MAX_TOOL_RESULT_CHARS {
        return raw.to_string();
    }
    let head_end = raw
        .char_indices()
        .nth(TOOL_RESULT_HEAD_CHARS)
        .map(|(i, _)| i)
        .unwrap_or(raw.len());
    let tail_start = raw
        .char_indices()
        .nth(total_chars.saturating_sub(TOOL_RESULT_TAIL_CHARS))
        .map(|(i, _)| i)
        .unwrap_or(0);
    let omitted = total_chars.saturating_sub(TOOL_RESULT_HEAD_CHARS + TOOL_RESULT_TAIL_CHARS);
    let safe_id: String = call_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(64)
        .collect();
    let tmp_dir = home_dir.join("tmp");
    let spill_path = tmp_dir.join(format!("tool-{safe_id}.txt"));
    let saved_note = if std::fs::create_dir_all(&tmp_dir).is_ok()
        && std::fs::write(&spill_path, raw).is_ok()
    {
        format!("; full output saved to {} (use `read` with offset/limit)", spill_path.display())
    } else {
        String::new()
    };
    format!(
        "{}\n\n… [output truncated: omitted {omitted} of {total_chars} chars{saved_note}] …\n\n{}",
        &raw[..head_end],
        &raw[tail_start..]
    )
}

/// Tool results older than this many turns are pruned by micro-compaction.
pub const KEEP_RECENT_TURNS: usize = 4;
/// Retained character budget for tool output in the recent window.
pub const MAX_TOOL_CHARS: usize = 2000;
/// Preview length for `ToolStarted.arguments_preview`.
const ARGS_PREVIEW_CHARS: usize = 200;
/// Preview length for `ToolFinished.output_preview`.
const OUTPUT_PREVIEW_CHARS: usize = 400;
/// Default number of retries for a retryable mid-stream provider failure when
/// the deployment has not configured `porcupine_core::Config::max_retries`.
/// (Mirrors the provider transport default of 3.)
const DEFAULT_STREAM_MAX_RETRIES: u32 = 3;

/// Result of a compaction pass (automatic or manual).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactOutcome {
    /// Estimated transcript tokens before the pass.
    pub tokens_before: u64,
    /// Estimated transcript tokens after the pass.
    pub tokens_after: u64,
    /// Number of entries pruned or summarised.
    pub pruned_entries: usize,
    /// Whether a strong compaction pass ran.
    pub strong: bool,
}

/// Snapshot of live token usage, prefix sizes, and prompt-cache efficiency
/// (used by the `/tokens` diagnostic command).
#[derive(Debug, Clone)]
pub struct TokenDiagnostics {
    pub system_tokens_est: u64,
    pub active_tool_count: usize,
    pub active_tool_tokens_est: u64,
    pub deferred_tool_count: usize,
    pub deferred_tool_tokens_saved_est: u64,
    pub message_count: usize,
    pub transcript_tokens_est: u64,
    pub last_prompt_tokens: u64,
    pub context_window: u64,
    pub auto_compact_threshold: f32,
    pub auto_compact_max_tokens: u64,
    pub compactions_count: u64,
    pub usage: Usage,
    pub cost_usd: f64,
    pub estimated_cache_savings_usd: f64,
}

/// Shared, cheaply clonable state of an [`AgentRuntime`].
pub(crate) struct RuntimeState {
    pub(crate) session_id: String,
    pub(crate) config: RwLock<AgentConfig>,
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) store: Option<Arc<SessionStore>>,
    pub(crate) registry: RwLock<Arc<ToolRegistry>>,
    pub(crate) policy: RwLock<Arc<PolicyEngine>>,
    pub(crate) approval: RwLock<Option<Arc<dyn ApprovalCallback>>>,
    pub(crate) auto_gate: Arc<crate::auto_gate::LlmAutoGate>,
    pub(crate) llm_auto_gate_enabled: AtomicBool,
    pub(crate) subagent_model: RwLock<Option<Model>>,
    pub(crate) subagent_provider: RwLock<Option<Arc<dyn Provider>>>,
    pub(crate) subagent_thinking: RwLock<Option<ThinkingLevel>>,
    pub(crate) sandbox: bool,
    pub(crate) system_prompt: RwLock<String>,
    /// Loaded context documents + skills, re-rendered into `system_prompt` on
    /// every `/trust` reload.
    pub(crate) resources: RwLock<LoadedResources>,
    pub(crate) messages: Mutex<Vec<Message>>,
    pub(crate) plan: RwLock<Option<PlanRecord>>,
    pub(crate) usage: Mutex<Usage>,
    pub(crate) last_prompt_tokens: AtomicU64,
    pub(crate) last_prompt_msg_count: AtomicU64,
    pub(crate) auto_compact_max_tokens: AtomicU64,
    pub(crate) compactions_count: AtomicU64,
    pub(crate) cost_usd: RwLock<f64>,
    pub(crate) cancel: RwLock<CancellationToken>,
    pub(crate) steer: Mutex<VecDeque<String>>,
    pub(crate) follow_ups: Mutex<VecDeque<String>>,
    pub(crate) events: broadcast::Sender<AgentEvent>,
    pub(crate) subagent_events: broadcast::Sender<SubagentRunInfo>,
    /// When true, [`AgentRuntime::set_adaptive_thinking`] lets the runtime
    /// pick a concrete thinking level per turn
    /// (`crate::adaptive::resolve_adaptive_thinking`) instead of sending the
    /// fixed `config.thinking_level`. Default false: the persisted/config
    /// level is used verbatim.
    pub(crate) adaptive: AtomicBool,
    /// The level actually sent with the most recent request (adaptive or
    /// fixed). Diagnostics only; `None` until the first request.
    pub(crate) last_thinking: RwLock<Option<ThinkingLevel>>,
    /// Explicit retry budget for retryable mid-stream provider failures.
    /// `None` derives it from configuration
    /// (`porcupine_core::Config::max_retries`).
    pub(crate) stream_max_retries: RwLock<Option<u32>>,
    /// When true (during `/plan` drafting), mutating tools & mutating bash
    /// commands are blocked fail-closed.
    pub(crate) plan_fence: AtomicBool,
    /// Recently written/edited file paths in this session (for write-then-execute
    /// script safety scanning in Auto mode).
    pub(crate) recent_written_files: Mutex<VecDeque<String>>,
}

impl RuntimeState {
    pub(crate) fn cancel_token(&self) -> CancellationToken {
        self.cancel.read().clone()
    }

    /// Broadcast an event. A send error only means nobody is listening.
    pub(crate) fn emit(&self, event: AgentEvent) {
        let _ = self.events.send(event);
    }

    /// Heal the live transcript so it is provider-valid: no `ToolCall` without
    /// a matching `ToolResult` (and vice versa). Returns the sanitize report;
    /// only logged when something was actually removed.
    pub(crate) fn sanitize_live_history(&self) -> crate::resilience::SanitizeReport {
        let report = {
            let mut messages = self.messages.lock();
            resilience::sanitize_history_for_provider(&mut messages)
        };
        if !report.is_empty() {
            debug!(
                orphan_tool_uses_removed = report.orphan_tool_uses_removed,
                orphan_tool_results_removed = report.orphan_tool_results_removed,
                messages_removed = report.messages_removed,
                "sanitized transcript for provider"
            );
        }
        report
    }

    /// Maximum retries for a retryable mid-stream provider failure.
    ///
    /// An explicit budget set through [`AgentRuntime::set_stream_max_retries`]
    /// wins; otherwise the configured `porcupine_core::Config::max_retries`
    /// (falling back to [`DEFAULT_STREAM_MAX_RETRIES`] when unset).
    pub(crate) fn stream_max_retries(&self) -> u32 {
        if let Some(explicit) = *self.stream_max_retries.read() {
            return explicit;
        }
        let configured = porcupine_core::Config::default().max_retries;
        if configured == 0 {
            DEFAULT_STREAM_MAX_RETRIES
        } else {
            configured
        }
    }

    /// Snapshot of the live configuration.
    pub(crate) fn config_snapshot(&self) -> AgentConfig {
        self.config.read().clone()
    }

    /// True when adaptive thinking is enabled for this runtime.
    pub(crate) fn adaptive_enabled(&self) -> bool {
        self.adaptive.load(Ordering::Acquire)
    }

    /// Remember the thinking level actually used for a request.
    pub(crate) fn record_thinking(&self, level: ThinkingLevel) {
        *self.last_thinking.write() = Some(level);
        adaptive::record_effective_thinking(level);
    }

    /// The thinking level used for the most recent request, if any.
    pub(crate) fn last_thinking(&self) -> Option<ThinkingLevel> {
        *self.last_thinking.read()
    }

    /// Resolve the thinking level for the *next* request.
    ///
    /// When adaptive mode is off this is the configured level, untouched
    /// (the default, so existing behaviour is unchanged). When it is on, the
    /// level is computed from the prompt text of the latest user message, the
    /// number of registered tool definitions and the transcript length — the
    /// configured `thinking_level` is never mutated.
    pub(crate) fn resolve_thinking_level(&self) -> ThinkingLevel {
        if !self.adaptive_enabled() {
            return self.config.read().thinking_level;
        }
        self.resolve_adaptive_now()
    }

    /// Resolve the adaptive level from the *current* transcript state (the
    /// latest user message, the live tool count and the transcript length).
    /// Bypasses the `adaptive` toggle — callers decide when it applies.
    pub(crate) fn resolve_adaptive_now(&self) -> ThinkingLevel {
        let prompt = self.latest_user_prompt();
        let tool_count = self.registry().definitions().len();
        let history_len = self.messages.lock().len();
        adaptive::resolve_adaptive_thinking(&prompt, tool_count, history_len)
    }

    /// Text of the most recent user message in the transcript (the prompt for
    /// the turn currently being built). Empty when there is none.
    pub(crate) fn latest_user_prompt(&self) -> String {
        let messages = self.messages.lock();
        messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(|m| m.text())
            .unwrap_or_default()
    }

    /// Cheap clone of the live registry handle.
    pub(crate) fn registry(&self) -> Arc<ToolRegistry> {
        self.registry.read().clone()
    }

    /// Register (or replace) a tool in the live registry.
    pub(crate) fn register_tool(&self, tool: Arc<dyn porcupine_core::ToolTrait>) {
        let mut reg = (*self.registry()).clone();
        reg.register(tool);
        *self.registry.write() = Arc::new(reg);
    }

    /// Register a tool in the deferred catalog (zero eager schema token overhead).
    pub(crate) fn register_deferred_tool(&self, tool: Arc<dyn porcupine_core::ToolTrait>) {
        let mut reg = (*self.registry()).clone();
        reg.register_deferred(tool);
        *self.registry.write() = Arc::new(reg);
    }

    /// Remove a tool from the live registry by name.
    pub(crate) fn remove_tool(&self, name: &str) -> bool {
        let mut reg = (*self.registry()).clone();
        let removed = reg.remove(name);
        if removed {
            *self.registry.write() = Arc::new(reg);
        }
        removed
    }

    pub(crate) fn current_model(&self) -> Model {
        self.config.read().model.clone()
    }

    /// State directory handed to tools (literature/experiments ledgers).
    pub(crate) fn home_dir(&self) -> PathBuf {
        porcupine_core::Config::resolve_home_dir()
    }

    /// Persist a message when a store is attached. Store failures are logged
    /// and surfaced as non-fatal events rather than aborting the turn.
    pub(crate) fn persist_message(&self, message: &Message) {
        if let Some(store) = &self.store {
            if let Err(e) = store.append_message(&self.session_id, message) {
                warn!("failed to persist message: {e}");
                self.emit(AgentEvent::Error {
                    message: format!("session persistence failed: {e}"),
                    fatal: false,
                });
            }
        }
    }

    pub(crate) fn persist_plan(&self, plan: &PlanRecord) {
        if let Some(store) = &self.store {
            if let Err(e) = store.append_plan(&self.session_id, plan) {
                warn!("failed to persist plan: {e}");
                self.emit(AgentEvent::Error {
                    message: format!("plan persistence failed: {e}"),
                    fatal: false,
                });
            }
        }
    }

    pub(crate) fn persist_compaction(&self, summary: &str, tokens_before: u64, tokens_after: u64) {
        if let Some(store) = &self.store {
            let through = store.head(&self.session_id).ok().flatten();
            if let Err(e) = store.append_compaction(
                &self.session_id,
                summary,
                through,
                Some(tokens_before),
                Some(tokens_after),
            ) {
                warn!("failed to persist compaction: {e}");
            }
        }
    }

    /// Replace the live plan (memory + plan tool) and broadcast it.
    pub(crate) fn replace_plan(&self, plan: Option<PlanRecord>) {
        *self.plan.write() = plan.clone();
        self.registry().set_plan(plan.clone());
        if let Some(plan) = plan {
            self.emit(AgentEvent::PlanUpdated { plan });
        }
    }

    /// Accumulate usage/cost and publish the running totals.
    pub(crate) fn record_usage(&self, delta: &Usage, model: &Model) -> (Usage, f64) {
        let prompt = delta.prompt_tokens();
        if prompt > 0 {
            self.last_prompt_tokens.store(prompt, Ordering::Relaxed);
            let msg_count = self.messages.lock().len() as u64;
            self.last_prompt_msg_count
                .store(msg_count, Ordering::Relaxed);
        }
        let total_usage = {
            let mut total = self.usage.lock();
            total.add(delta);
            *total
        };
        let turn_cost = delta.cost_usd(&model.cost);
        let total_cost = {
            let mut cost = self.cost_usd.write();
            *cost += turn_cost;
            *cost
        };
        self.emit(AgentEvent::UsageUpdated {
            usage: total_usage,
            cost_usd: total_cost,
            model: model.full_ref(),
        });
        (total_usage, total_cost)
    }

    /// Accumulate usage/cost for auxiliary calls (summarizer, distiller, auto-gate)
    /// WITHOUT overwriting `last_prompt_tokens` / `last_prompt_msg_count`.
    pub(crate) fn record_aux_usage(&self, delta: &Usage, model: &Model) -> (Usage, f64) {
        let total_usage = {
            let mut total = self.usage.lock();
            total.add(delta);
            *total
        };
        let turn_cost = delta.cost_usd(&model.cost);
        let total_cost = {
            let mut cost = self.cost_usd.write();
            *cost += turn_cost;
            *cost
        };
        self.emit(AgentEvent::UsageUpdated {
            usage: total_usage,
            cost_usd: total_cost,
            model: model.full_ref(),
        });
        (total_usage, total_cost)
    }

    /// Append a user message: transcript + store + event.
    /// Attaches any relevant `<porcupine_recalled_logs>` once at ingestion so
    /// historical user messages stay 100% byte-stable for provider KV caching.
    pub(crate) fn push_user_message(&self, text: String) {
        let mut blocks = vec![ContentBlock::text(text.clone())];
        let mem = porcupine_tools::memory::MemoryStore::new(self.home_dir());
        let recalled = mem.recall_relevant(&text, 5);
        if !recalled.is_empty() {
            let mut log_block = String::from("\n\n<porcupine_recalled_logs>\n");
            for item in recalled {
                log_block.push_str("- ");
                log_block.push_str(&item);
                log_block.push('\n');
            }
            log_block.push_str("</porcupine_recalled_logs>");
            blocks.push(ContentBlock::text(log_block));
        }
        let message = Message::new(Role::User, blocks);
        self.messages.lock().push(message.clone());
        self.persist_message(&message);
        self.emit(AgentEvent::Message { message });
    }

    /// Replace the loaded resources and re-render the system prompt in place.
    pub(crate) fn apply_resources(&self, resources: LoadedResources) {
        let (config, plan, deferred_summary) = {
            let config = self.config.read().clone();
            let plan = self.plan.read().clone();
            let deferred_summary = self.registry().deferred_summary();
            (config, plan, deferred_summary)
        };
        let prompt = build_system_prompt_with_resources_and_deferred(
            &config,
            plan.as_ref(),
            Some(&resources),
            &deferred_summary,
        );
        *self.resources.write() = resources;
        *self.system_prompt.write() = prompt;
    }

    /// Re-render the frozen system prompt after deferred tools are registered.
    pub(crate) fn refresh_system_prompt_for_tools(&self) {
        let resources = self.resources.read().clone();
        self.apply_resources(resources);
    }
}

/// The agent runtime. Always used behind an [`Arc`].
pub struct AgentRuntime {
    pub(crate) state: Arc<RuntimeState>,
    pub(crate) subagents: Arc<SubagentShared>,
}

impl AgentRuntime {
    /// Build a runtime, restoring session state when a store is attached, and
    /// register the `subagent` tool into `deps.registry`.
    pub fn new(config: AgentConfig, deps: AgentDeps) -> Result<Arc<Self>> {
        validate_config(&config)?;
        let AgentDeps {
            provider,
            store,
            registry,
            policy,
            approval,
            sandbox,
        } = deps;

        let mut messages: Vec<Message> = Vec::new();
        let mut restored_plan: Option<PlanRecord> = None;

        if let Some(store) = &store {
            // Ensure the session row exists (create when missing), then
            // restore its transcript head path and latest plan.
            if store.get_session(&config.session_id)?.is_none() {
                store.create_session_with_id(
                    &config.session_id,
                    config.session_title.as_deref(),
                    &config.cwd.to_string_lossy(),
                    Some(&config.model.full_ref()),
                )?;
            }
            messages = store.messages(&config.session_id)?;
            restored_plan = store.latest_plan(&config.session_id)?;
        }

        // The state directory is resolved from the environment
        // (`$PORCUPINE_RS_HOME` / `$HOME/.porcupine-rs`) so `AgentConfig` stays
        // struct-literal compatible for existing callers.
        let resources = load_resources(
            &porcupine_core::Config {
                home_dir: porcupine_core::Config::resolve_home_dir(),
                cwd: config.cwd.clone(),
                ..porcupine_core::Config::default()
            },
            &config.cwd,
        );
        let deferred_summary = registry.deferred_summary();
        let system_prompt = build_system_prompt_with_resources_and_deferred(
            &config,
            restored_plan.as_ref(),
            Some(&resources),
            &deferred_summary,
        );

        // Restore the plan into the plan tool before anything can call it.
        registry.set_plan(restored_plan.clone());
        let registry = Arc::new(registry);

        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let (subagent_events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);

        let auto_gate = Arc::new(crate::auto_gate::LlmAutoGate::new(
            provider.clone(),
            config.model.clone(),
        ));
        let state = Arc::new(RuntimeState {
            session_id: config.session_id.clone(),
            config: RwLock::new(config.clone()),
            provider,
            store,
            registry: RwLock::new(registry.clone()),
            policy: RwLock::new(policy),
            approval: RwLock::new(approval),
            auto_gate,
            llm_auto_gate_enabled: AtomicBool::new(false),
            subagent_model: RwLock::new(None),
            subagent_provider: RwLock::new(None),
            subagent_thinking: RwLock::new(None),
            sandbox,
            system_prompt: RwLock::new(system_prompt),
            resources: RwLock::new(resources),
            messages: Mutex::new(messages),
            plan: RwLock::new(restored_plan),
            usage: Mutex::new(Usage::default()),
            last_prompt_tokens: AtomicU64::new(0),
            last_prompt_msg_count: AtomicU64::new(0),
            auto_compact_max_tokens: AtomicU64::new(DEFAULT_AUTO_COMPACT_MAX_TOKENS),
            compactions_count: AtomicU64::new(0),
            cost_usd: RwLock::new(0.0),
            cancel: RwLock::new(CancellationToken::new()),
            steer: Mutex::new(VecDeque::new()),
            follow_ups: Mutex::new(VecDeque::new()),
            events,
            subagent_events,
            adaptive: AtomicBool::new(false),
            last_thinking: RwLock::new(None),
            stream_max_retries: RwLock::new(None),
            plan_fence: AtomicBool::new(false),
            recent_written_files: Mutex::new(VecDeque::with_capacity(16)),
        });

        let subagents = Arc::new(SubagentShared::new(
            state.clone(),
            config.max_subagent_concurrency.max(1),
        ));
        let runtime = Arc::new(Self { state, subagents });

        // Register the `subagent` tool so the model can delegate. `register`
        // takes `&mut self`, so the shared handle is replaced with the updated
        // registry.
        let had_tools = !runtime.state.registry().names().is_empty();
        runtime
            .state
            .register_tool(Arc::new(SubagentTool::new(runtime.clone())));
        if had_tools {
            runtime.state.register_deferred_tool(Arc::new(
                crate::subagent::SendToSubagentTool::new(runtime.subagents.clone(), "parent"),
            ));
            runtime.state.register_deferred_tool(Arc::new(
                crate::subagent::StopSubagentTool::new(runtime.subagents.clone()),
            ));
            runtime.state.register_deferred_tool(Arc::new(
                crate::subagent::CheckMessagesTool::new(
                    runtime.subagents.clone(),
                    "parent",
                    "parent",
                ),
            ));
        }

        Ok(runtime)
    }

    // -- accessors ---------------------------------------------------------

    /// Id of the session this runtime writes to. For subagents this is the
    /// parent session id (used for provider attribution).
    pub fn session_id(&self) -> String {
        self.state.session_id.clone()
    }

    pub fn model(&self) -> Model {
        self.state.current_model()
    }

    pub fn config_snapshot(&self) -> AgentConfig {
        self.state.config.read().clone()
    }

    pub fn events(&self) -> broadcast::Receiver<AgentEvent> {
        self.state.events.subscribe()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.state.events.subscribe()
    }

    pub fn subagent_events(&self) -> broadcast::Receiver<SubagentRunInfo> {
        self.state.subagent_events.subscribe()
    }

    pub fn plan(&self) -> Option<PlanRecord> {
        self.state.plan.read().clone()
    }

    pub fn set_plan(&self, plan: Option<PlanRecord>) {
        self.state.replace_plan(plan);
    }

    pub fn subagents(&self) -> Vec<SubagentRunInfo> {
        self.subagents.snapshot()
    }

    /// Bounded concurrency of the subagent pool.
    pub fn subagents_concurrency(&self) -> usize {
        self.subagents.concurrency()
    }

    /// Point subagent recall persistence at the effective config home + session.
    pub fn configure_subagent_storage(&self, home_dir: &std::path::Path, session_id: &str) {
        self.subagents
            .configure_persistence(home_dir.to_path_buf(), session_id.to_string());
    }

    /// Push the effective agent-profile catalogue (built-ins + user profiles)
    /// into the subagent pool so the `subagent` tool can resolve `@name`s.
    pub fn set_agent_profiles(&self, profiles: Vec<AgentProfile>) {
        self.subagents.set_profiles(profiles);
    }

    /// Recall a finished (or active) subagent run by id, id prefix or tag.
    pub fn recall_subagent(&self, id_or_tag: &str) -> Option<SubagentRecord> {
        self.subagents.recall(id_or_tag)
    }

    /// Cancel a running subagent by id, id prefix or tag.
    pub fn kill_subagent(&self, id_or_tag: &str) -> bool {
        self.subagents.kill(id_or_tag)
    }

    /// Persisted subagent records for this parent session, newest first.
    pub fn subagent_records(&self) -> Vec<SubagentRecord> {
        self.subagents.records()
    }

    pub fn messages(&self) -> Vec<Message> {
        self.state.messages.lock().clone()
    }

    /// Number of messages currently in the live transcript without cloning them.
    pub fn message_count(&self) -> usize {
        self.state.messages.lock().len()
    }

    pub fn usage(&self) -> Usage {
        *self.state.usage.lock()
    }

    /// Prompt tokens reported on the most recent single API request (true
    /// context-window occupancy, rather than cumulative session usage).
    pub fn last_prompt_tokens(&self) -> u64 {
        self.state.last_prompt_tokens.load(Ordering::Relaxed)
    }

    pub fn cost_usd(&self) -> f64 {
        *self.state.cost_usd.read()
    }

    /// Token of the currently running turn (fresh per turn).
    pub fn cancel_token(&self) -> CancellationToken {
        self.state.cancel_token()
    }

    /// Cancel the running turn and every active subagent.
    /// Cancel only the active Main Agent turn. Running subagents stay alive
    /// until stopped explicitly via `/kill @<name>` or `kill_subagent(...)`.
    pub fn cancel(&self) {
        self.state.cancel_token().cancel();
    }

    /// Explicitly cancel every active subagent (used by `/kill all`).
    pub fn cancel_all_subagents(&self) {
        self.subagents.cancel_all();
    }

    /// Update the live subagent concurrency limit (from `/settings`).
    pub fn set_subagent_concurrency(&self, limit: usize) {
        let clamped = limit.clamp(1, 32);
        self.state.config.write().max_subagent_concurrency = clamped;
        self.subagents.set_concurrency(clamped);
    }

    /// Set (or clear) the user's default reasoning/thinking level for subagents.
    /// `None` means inherit the Main Agent's current thinking level.
    pub fn set_subagent_thinking(&self, level: Option<ThinkingLevel>) {
        *self.state.subagent_thinking.write() = level;
    }

    /// Return the user's configured default subagent thinking level override.
    pub fn subagent_thinking(&self) -> Option<ThinkingLevel> {
        *self.state.subagent_thinking.read()
    }

    /// Queue a user message injected before the next model call.
    pub fn steer(&self, text: impl Into<String>) {
        let text = text.into();
        if text.trim().is_empty() {
            return;
        }
        self.state.steer.lock().push_back(text);
    }

    /// Queue an extra cycle processed after the assistant's final answer.
    pub fn follow_up(&self, text: impl Into<String>) {
        let text = text.into();
        if text.trim().is_empty() {
            return;
        }
        self.state.follow_ups.lock().push_back(text);
    }

    /// Pop the most recently queued follow-up prompt (for inline editing).
    pub fn pop_last_follow_up(&self) -> Option<String> {
        self.state.follow_ups.lock().pop_back()
    }

    /// Clear all queued follow-up prompts.
    pub fn clear_follow_ups(&self) {
        self.state.follow_ups.lock().clear();
    }

    pub fn set_mode(&self, mode: InteractionMode) {
        self.state.config.write().mode = mode;
        *self.state.policy.write() = Arc::new(PolicyEngine::new(mode));
    }

    pub fn set_model(&self, model: Model) {
        self.state.auto_gate.set_model(model.clone());
        self.state.config.write().model = model;
    }

    /// Set an optional model (and provider) override for spawned subagents.
    /// `None` resets subagents to inherit the active session's model.
    pub fn set_subagent_model(
        &self,
        model: Option<Model>,
        provider: Option<Arc<dyn Provider>>,
    ) {
        *self.state.subagent_model.write() = model;
        *self.state.subagent_provider.write() = provider;
    }

    /// Replace the interactive approval callback (used in `Ask`/`Normal` modes).
    pub fn set_approval(&self, callback: Option<Arc<dyn ApprovalCallback>>) {
        *self.state.approval.write() = callback;
    }

    /// Enable or disable the fail-closed LLM advisory safety gate for
    /// non-hardline `Dangerous` operations when running in `Auto` mode.
    pub fn set_llm_auto_gate(&self, enabled: bool) {
        self.state
            .llm_auto_gate_enabled
            .store(enabled, Ordering::Relaxed);
    }

    pub fn set_thinking_level(&self, level: ThinkingLevel) {
        self.state.config.write().thinking_level = level;
    }

    /// Update the auto-compaction fraction of the model context window (clamped to 0.05..=0.98).
    pub fn set_auto_compact_threshold(&self, threshold: f32) {
        self.state.config.write().auto_compact_threshold = threshold.clamp(0.05, 0.98);
    }

    /// Update the optional hard token ceiling for auto-compaction (`0` = pure % of context window).
    pub fn set_auto_compact_max_tokens(&self, max_tokens: u64) {
        self.state
            .auto_compact_max_tokens
            .store(max_tokens, Ordering::Relaxed);
    }

    /// Snapshot live token usage, prefix sizes, and cache efficiency for `/tokens`.
    pub fn token_diagnostics(&self) -> TokenDiagnostics {
        let model = self.state.current_model();
        let cfg = self.state.config_snapshot();
        let system_tokens_est = (self.state.system_prompt.read().chars().count() as u64).div_ceil(4);
        let reg = self.state.registry();
        let active_defs = reg.active_definitions();
        let deferred_defs = reg.deferred_definitions();
        let active_tool_count = active_defs.len();
        let active_tool_tokens_est = estimate_tool_defs_tokens(&active_defs);
        let deferred_tool_count = deferred_defs.len();
        let deferred_tool_tokens_saved_est = estimate_tool_defs_tokens(&deferred_defs);
        let (message_count, transcript_tokens_est) = {
            let msgs = self.state.messages.lock();
            (msgs.len(), compaction::estimate_transcript_tokens(&msgs))
        };
        let usage = self.usage();
        let cost_usd = self.cost_usd();
        let uncached_equiv = (usage.cache_read_tokens as f64)
            * (model.cost.input - model.cost.cache_read).max(0.0)
            / 1_000_000.0;
        TokenDiagnostics {
            system_tokens_est,
            active_tool_count,
            active_tool_tokens_est,
            deferred_tool_count,
            deferred_tool_tokens_saved_est,
            message_count,
            transcript_tokens_est,
            last_prompt_tokens: self.last_prompt_tokens(),
            context_window: model.context_window,
            auto_compact_threshold: cfg.auto_compact_threshold,
            auto_compact_max_tokens: self.state.auto_compact_max_tokens.load(Ordering::Relaxed),
            compactions_count: self.state.compactions_count.load(Ordering::Relaxed),
            usage,
            cost_usd,
            estimated_cache_savings_usd: uncached_equiv,
        }
    }

    /// Enable or disable adaptive thinking for this runtime.
    ///
    /// When enabled, every request resolves a concrete thinking level from the
    /// turn's prompt, the live tool count and the transcript length via
    /// [`crate::adaptive::resolve_adaptive_thinking`] instead of sending
    /// [`AgentRuntime::set_thinking_level`]'s fixed level. The configured level
    /// is left untouched, so turning adaptive mode off restores it verbatim.
    ///
    /// Mirrors `config.adaptive_thinking` in `porcupine_core::Config`; the
    /// runtime keeps its own toggle so `AgentConfig` stays struct-literal
    /// compatible for existing callers.
    pub fn set_adaptive_thinking(&self, enabled: bool) {
        self.state.adaptive.store(enabled, Ordering::Release);
    }

    /// True when adaptive thinking is enabled on this runtime.
    pub fn adaptive_thinking(&self) -> bool {
        self.state.adaptive_enabled()
    }

    /// Override the retry budget for retryable mid-stream provider failures
    /// (a dropped SSE connection, a 429/5xx that outlasted the transport's own
    /// retries, a stream that ended without a terminal event). `0` disables
    /// runtime-level retries; unset derives the budget from
    /// `porcupine_core::Config::max_retries`.
    pub fn set_stream_max_retries(&self, retries: u32) {
        *self.state.stream_max_retries.write() = Some(retries);
    }

    /// The retry budget currently in effect for retryable stream failures.
    pub fn stream_max_retries(&self) -> u32 {
        self.state.stream_max_retries()
    }

    /// The thinking level sent with the most recent request (adaptive or
    /// fixed). `None` until the first request is built. Diagnostics/tests
    /// only — the value is not persisted.
    pub fn last_effective_thinking(&self) -> Option<ThinkingLevel> {
        self.state.last_thinking()
    }

    /// The thinking level the next request would use, without sending one.
    ///
    /// When adaptive mode is off this is the configured
    /// [`AgentRuntime::set_thinking_level`] value. When it is on, `prompt`
    /// replaces the latest user message as the prompt text (pass the prompt
    /// you are about to send); the tool count and transcript length are read
    /// live. Useful for diagnostics (`/adaptive`, RPC status) and tests.
    pub fn effective_thinking_for_prompt(&self, prompt: &str) -> ThinkingLevel {
        if !self.adaptive_thinking() {
            return self.state.config.read().thinking_level;
        }
        adaptive::resolve_adaptive_thinking(
            prompt,
            self.state.registry().definitions().len(),
            self.state.messages.lock().len(),
        )
    }

    /// The level adaptive mode *would* pick for the current transcript state,
    /// regardless of whether the toggle is on. `None` when adaptive mode is
    /// off (nothing to preview free of the toggle). Diagnostics only.
    pub fn preview_adaptive_thinking(&self) -> Option<ThinkingLevel> {
        self.adaptive_thinking()
            .then(|| self.state.resolve_adaptive_now())
    }

    /// Register (or replace) a tool in the live registry.
    ///
    /// The registry is swapped atomically: any subsequent request, tool call
    /// or [`AgentRuntime::registry`] snapshot sees the new tool immediately.
    /// Used by the server's MCP hot-reload (`/api/mcp/reload`).
    pub fn register_tool(&self, tool: Arc<dyn porcupine_core::ToolTrait>) {
        self.state.register_tool(tool);
    }

    /// Remove a tool from the live registry by name.
    pub fn remove_tool(&self, name: &str) -> bool {
        self.state.remove_tool(name)
    }

    /// Register several tools in one call (see [`AgentRuntime::register_tool`]).
    pub fn register_tools(&self, tools: &[Arc<dyn porcupine_core::ToolTrait>]) {
        for tool in tools {
            self.state.register_tool(tool.clone());
        }
    }

    /// Register several deferred tools behind `capability_search` + `invoke_tool`
    /// and refresh the frozen deferred-tool index in the system prompt.
    pub fn register_deferred_tools(&self, tools: &[Arc<dyn porcupine_core::ToolTrait>]) {
        if tools.is_empty() {
            return;
        }
        let mut reg = (*self.state.registry()).clone();
        for tool in tools {
            reg.register_deferred(tool.clone());
        }
        *self.state.registry.write() = Arc::new(reg);
        self.state.refresh_system_prompt_for_tools();
    }

    /// Reset the in-memory transcript for `/clear`. The store is untouched, so
    /// a resumed session still restores what was persisted.
    pub fn clear_messages(&self) {
        self.state.messages.lock().clear();
        self.state.last_prompt_tokens.store(0, Ordering::Relaxed);
        self.state.last_prompt_msg_count.store(0, Ordering::Relaxed);
    }

    /// Truncate the in-memory transcript back to `len` messages (used by `/rewind`)
    /// and reset cached prompt-token anchors.
    pub fn rewind_messages_to(&self, len: usize) {
        let mut msgs = self.state.messages.lock();
        if len < msgs.len() {
            msgs.truncate(len);
        }
        self.state.last_prompt_tokens.store(0, Ordering::Relaxed);
        self.state.last_prompt_msg_count.store(0, Ordering::Relaxed);
    }

    /// Distill durable user preferences and corrections from the current transcript
    /// into `<home>/memory/{LEARNING,USER,MEMORY}.md`.
    pub async fn distill_learnings(&self) -> crate::distiller::DistillReport {
        let messages = self.messages();
        let model = self.model();
        let home_dir = self.state.home_dir();
        let session_id = self.session_id();
        crate::distiller::distill_session_learnings(
            &self.state.provider,
            &model,
            &messages,
            &home_dir,
            &session_id,
        )
        .await
    }

    pub fn registry(&self) -> Arc<ToolRegistry> {
        self.state.registry()
    }

    // -- context & skills --------------------------------------------------

    /// The snapshot of context documents and skills currently folded into the
    /// system prompt.
    pub fn resources(&self) -> LoadedResources {
        self.state.resources.read().clone()
    }

    /// The system prompt currently sent to the provider.
    pub fn system_prompt(&self) -> String {
        self.state.system_prompt.read().clone()
    }

    /// Replace the loaded resources and re-render the system prompt. Call this
    /// at startup (after `/trust`, or with any custom [`LoadedResources`]) and
    /// after every trust change.
    pub fn set_resources(&self, resources: LoadedResources) {
        self.state.apply_resources(resources);
    }

    /// Re-read context documents and skills from disk using `cfg` (state
    /// directory, trusted projects, workspace cwd) and refresh the prompt.
    /// Returns the freshly loaded resources.
    pub fn reload_resources(&self, cfg: &porcupine_core::Config) -> LoadedResources {
        let resources = load_resources(cfg, &cfg.cwd);
        self.state.apply_resources(resources.clone());
        resources
    }

    /// Re-scan `home_dir`/`workspace` from scratch. Convenience wrapper for the
    /// CLI's `/trust` handler, which has a `Config` but no [`LoadedResources`].
    pub fn reload_resources_from(
        &self,
        home_dir: &std::path::Path,
        workspace: &std::path::Path,
    ) -> LoadedResources {
        let cfg = porcupine_core::Config {
            home_dir: home_dir.to_path_buf(),
            cwd: workspace.to_path_buf(),
            ..porcupine_core::Config::default()
        };
        self.reload_resources(&cfg)
    }

    /// Combined `/trust` refresh: reload context files + skills into the
    /// system prompt and re-index the on-disk skills in `capability_search`.
    ///
    /// Returns the freshly loaded resources.
    pub fn refresh_after_trust(&self, cfg: &porcupine_core::Config) -> LoadedResources {
        let resources = load_resources(cfg, &cfg.cwd);
        self.state.apply_resources(resources.clone());
        let indexed = porcupine_tools::capability::index_disk_skills_globally(
            &cfg.home_dir,
            Some(&cfg.cwd),
            &cfg.trusted_projects,
        );
        debug!("refreshed resources after trust: {indexed} disk skill(s) indexed");
        resources
    }

    /// Look up a skill by name in the live resources.
    pub fn resolve_skill(&self, name: &str) -> Option<crate::resources::Skill> {
        self.state.resources.read().resolve_skill(name).cloned()
    }

    /// Expand a `/skill:<name> <rest>` command into the skill body plus the
    /// user's remaining text. `None` when the input is not a skill command or
    /// the skill is unknown.
    pub fn expand_skill_prompt(&self, input: &str) -> Option<String> {
        self.state.resources.read().expand_skill_prompt(input)
    }

    /// Context paths loaded into the prompt (global + trusted workspace).
    pub fn context_paths(&self) -> Vec<PathBuf> {
        self.state.resources.read().context_paths()
    }

    /// True when the workspace is trusted and its `AGENTS.md` / skills loaded.
    pub fn workspace_trusted(&self) -> bool {
        self.state.resources.read().workspace_trusted
    }

    /// True when a workspace `AGENTS.md` exists but was skipped (untrusted).
    /// The CLI prints a `/trust` hint when this is true.
    pub fn workspace_context_skipped(&self) -> bool {
        self.state.resources.read().skipped_untrusted_workspace
    }

    /// Append user text to the in-memory transcript (no turn is run).
    ///
    /// Used by the CLI to inject a `/skill:<name>` body as the user message
    /// of a turn.
    pub fn append_user_message(&self, text: String) {
        self.state.push_user_message(text);
    }

    // -- turn loop ---------------------------------------------------------

    /// Run one full user turn: stream, execute tools, inject steering, process
    /// follow-ups, and return the accumulated outcome.
    pub async fn run_turn(self: &Arc<Self>, user_input: &str) -> Result<TurnOutcome> {
        self.run_turn_cancellable(user_input, None).await
    }

    /// Run a turn whose lifetime is also bound to `external`: when it fires the
    /// turn's own token is cancelled. Used by the subagent pool so a parent
    /// cancellation reaches the child immediately.
    pub(crate) async fn run_turn_cancellable(
        self: &Arc<Self>,
        user_input: &str,
        external: Option<CancellationToken>,
    ) -> Result<TurnOutcome> {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let session_id = self.state.session_id.clone();
        self.state.emit(AgentEvent::TurnStarted {
            turn_id: turn_id.clone(),
            session_id: session_id.clone(),
        });

        // A fresh cancellation token per turn, linked to `external` when given.
        let cancel = CancellationToken::new();
        let _cancel_link = external.map(|ext| {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                ext.cancelled().await;
                cancel.cancel();
            })
        });
        *self.state.cancel.write() = cancel.clone();

        // Persist + record the user message. A previous turn may have been
        // aborted mid-tool-call; heal the transcript first so the next
        // provider request is valid.
        self.state.sanitize_live_history();
        self.state.push_user_message(user_input.to_string());

        let mut totals = TurnTotals::default();
        // `0` means unlimited steps (no artificial cutoff).
        let max_steps = self.state.config.read().max_steps;
        let max_retries = self.state.stream_max_retries();
        let mut steps_used = 0usize;
        let mut follow_ups_used = 0usize;
        let mut overflow_retried = false;
        let mut last_tool_sig: Option<u64> = None;
        let mut repeat_tool_streak: usize = 0;

        loop {
            if cancel.is_cancelled() {
                return Ok(self.finish_cancelled(&turn_id, totals));
            }

            // Steering is injected before the next model call.
            self.inject_steer();

            // Micro/checkpoint compaction before the request (zero mutations while under ceiling).
            self.compact_before_request().await;

            let model = self.state.current_model();

            // ---- streaming phase (with retry recovery) ------------------
            let collected = match self
                .stream_step(&model, &cancel, max_retries, &mut totals)
                .await
            {
                StreamAttempt::Done(collected) => collected,
                StreamAttempt::Cancelled => {
                    // A cancelled turn can leave a partial tool-call record
                    // behind; heal before returning.
                    self.state.sanitize_live_history();
                    return Ok(self.finish_cancelled(&turn_id, totals));
                }
                StreamAttempt::Error(e) => {
                    if !overflow_retried && is_context_overflow_error(&e.to_string()) {
                        overflow_retried = true;
                        warn!(
                            error = %e,
                            "provider context overflow detected; running strong compaction and retrying once"
                        );
                        let _ = self.compact_now_with_summary().await;
                        continue;
                    }
                    self.state.sanitize_live_history();
                    self.emit_error(&e.to_string(), true);
                    return Err(e);
                }
            };

            totals.steps += 1;
            steps_used += 1;
            totals.text = collected.text.clone();
            totals.usage.add(&collected.usage);
            totals.cost_usd += collected.cost_usd;

            // ---- assistant message -------------------------------------
            let assistant = Message::new(Role::Assistant, collected.content.clone());
            self.state.messages.lock().push(assistant.clone());
            self.state.persist_message(&assistant);
            self.state.emit(AgentEvent::Message { message: assistant });

            if collected.tool_calls.is_empty() {
                last_tool_sig = None;
                repeat_tool_streak = 0;
                // Final answer for this cycle: process a queued follow-up if
                // one exists and the follow-up budget allows.
                if follow_ups_used < MAX_FOLLOW_UPS {
                    if let Some(follow) = self.state.follow_ups.lock().pop_front() {
                        follow_ups_used += 1;
                        steps_used = 0;
                        overflow_retried = false;
                        self.state.push_user_message(follow);
                        continue;
                    }
                }
                return Ok(self.finish(&turn_id, &session_id, collected, totals, &model));
            }

            // Repeat-tool loop guard: break out if the model emits the exact
            // same tool-call batch 4 times in a row.
            let batch_sig = hash_tool_batch(&collected.tool_calls);
            if last_tool_sig == Some(batch_sig) {
                repeat_tool_streak += 1;
            } else {
                last_tool_sig = Some(batch_sig);
                repeat_tool_streak = 1;
            }
            if repeat_tool_streak >= 4 {
                repeat_tool_streak = 0;
                for call in &collected.tool_calls {
                    self.emit_tool_started(call);
                    let guard_out = ToolOutput::error(
                        "error: repeat-tool guard tripped — identical tool call repeated 4 times consecutively. Change your approach, inspect the error, or explain the blocker to the user.",
                    );
                    self.emit_tool_finished(call, &guard_out, 0);
                    self.record_tool_output(call, &guard_out);
                }
                continue;
            }

            // ---- tool phase --------------------------------------------
            match self
                .run_tools(&collected.tool_calls, cancel.clone(), &mut totals)
                .await
            {
                ToolPhase::Cancelled => {
                    // The turn aborted with (at least) one tool call whose
                    // result was never recorded: heal before returning so the
                    // next turn starts from a provider-valid transcript.
                    self.state.sanitize_live_history();
                    return Ok(self.finish_cancelled(&turn_id, totals));
                }
                ToolPhase::Continue => {}
            }

            // Step budget for the tool-call loop (`0` = unlimited).
            if max_steps > 0 && steps_used >= max_steps {
                self.emit_error(
                    &format!(
                        "max steps reached ({max_steps} model iterations) without a final answer"
                    ),
                    false,
                );
                return Ok(self.finish_max_steps(&turn_id, &session_id, totals));
            }
        }
    }

    /// Enable or disable the read-only plan fence (blocks mutating tools during
    /// `/plan` drafting turns).
    pub fn set_plan_fence(&self, enabled: bool) {
        self.state.plan_fence.store(enabled, Ordering::Relaxed);
    }

    /// True when the read-only plan fence is currently active.
    pub fn plan_fence(&self) -> bool {
        self.state.plan_fence.load(Ordering::Relaxed)
    }

    fn check_tool_pre_guards(
        &self,
        call: &ToolCallRequest,
        registry: &ToolRegistry,
    ) -> Option<String> {
        if self.state.plan_fence.load(Ordering::Relaxed) {
            let is_allowed = matches!(call.name.as_str(), "plan" | "ask_question")
                || registry.get(&call.name).is_some_and(|t| t.read_only());
            if !is_allowed {
                return Some(format!(
                    "error: tool '{}' is blocked by the read-only /plan fence. Complete or exit plan mode before making mutations.",
                    call.name
                ));
            }
        }
        // Write-then-execute protection in Auto mode: if `bash` invokes a
        // script that this session recently wrote/edited, scan its contents
        // for hardline destructive patterns before execution.
        if call.name == "bash" && self.state.config.read().mode == InteractionMode::Auto {
            if let Some(cmd) = call.arguments.get("command").and_then(|v| v.as_str()) {
                let cwd = self.state.config.read().cwd.clone();
                let written: Vec<String> = self
                    .state
                    .recent_written_files
                    .lock()
                    .iter()
                    .cloned()
                    .collect();
                for path_str in written {
                    let basename = std::path::Path::new(&path_str)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("");
                    if (!path_str.is_empty() && cmd.contains(&path_str))
                        || (!basename.is_empty() && cmd.contains(basename))
                    {
                        let full = if std::path::Path::new(&path_str).is_absolute() {
                            std::path::PathBuf::from(&path_str)
                        } else {
                            cwd.join(&path_str)
                        };
                        if let Ok(content) = std::fs::read_to_string(&full) {
                            if let Some(reason) =
                                crate::auto_gate::scan_written_script_danger(&content)
                            {
                                return Some(format!(
                                    "error: write-then-execute guard blocked execution of recently written script '{}': {}",
                                    path_str, reason
                                ));
                            }
                        }
                    }
                }
            }
        }
        None
    }

    fn record_written_file_if_applicable(&self, call: &ToolCallRequest) {
        if matches!(call.name.as_str(), "write" | "edit") {
            if let Some(path) = call.arguments.get("path").and_then(|v| v.as_str()) {
                let mut recent = self.state.recent_written_files.lock();
                if !recent.iter().any(|p| p == path) {
                    if recent.len() >= 16 {
                        recent.pop_front();
                    }
                    recent.push_back(path.to_string());
                }
            }
        }
    }

    pub(crate) fn emit_error(&self, message: &str, fatal: bool) {
        self.state.emit(AgentEvent::Error {
            message: message.to_string(),
            fatal,
        });
    }

    /// One model step: send the request and consume the stream, retrying
    /// (bounded, exponential backoff) when the failure is retryable — e.g. a
    /// connection dropped mid-SSE, a 429/5xx that outlasted the transport's own
    /// retries, or a stream that ended without a terminal event.
    ///
    /// Cancellation always wins: a cancelled token short-circuits before any
    /// request is sent and while waiting between retries.
    async fn stream_step(
        &self,
        model: &Model,
        cancel: &CancellationToken,
        max_retries: u32,
        totals: &mut TurnTotals,
    ) -> StreamAttempt {
        let mut attempt: u32 = 0;
        // The first retryable failure of the step. A retry that then fails with
        // a *different* terminal error must not mask the original cause.
        let mut first_failure: Option<porcupine_core::PorcupineError> = None;
        loop {
            if cancel.is_cancelled() {
                return StreamAttempt::Cancelled;
            }
            let request = self.build_request(model);
            let step_started = Instant::now();
            let stream_result = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                res = self.state.provider.stream(request) => Some(res),
            };

            let mut rx = match stream_result {
                Some(Ok(rx)) => rx,
                Some(Err(e)) => {
                    if e.is_retryable()
                        && attempt < max_retries
                        && retry_worthwhile(&e, attempt, max_retries)
                    {
                        first_failure.get_or_insert_with(|| e.clone());
                        if self.retry_backoff(attempt, &e, cancel).await {
                            return StreamAttempt::Cancelled;
                        }
                        attempt += 1;
                        continue;
                    }
                    return StreamAttempt::Error(surface_failure(first_failure, e));
                }
                None => return StreamAttempt::Cancelled,
            };

            // ---- streaming phase ---------------------------------------
            match self.consume_stream(&mut rx, model, cancel).await {
                StreamPhase::Done(collected) => {
                    debug!(
                        elapsed_ms = step_started.elapsed().as_millis() as u64,
                        attempts = attempt + 1,
                        "model step complete"
                    );
                    return StreamAttempt::Done(collected);
                }
                StreamPhase::Cancelled { text } => {
                    totals.text = text;
                    return StreamAttempt::Cancelled;
                }
                StreamPhase::Error(e) => {
                    if e.is_retryable()
                        && attempt < max_retries
                        && !cancel.is_cancelled()
                        && retry_worthwhile(&e, attempt, max_retries)
                    {
                        first_failure.get_or_insert_with(|| e.clone());
                        if self.retry_backoff(attempt, &e, cancel).await {
                            return StreamAttempt::Cancelled;
                        }
                        attempt += 1;
                        continue;
                    }
                    return StreamAttempt::Error(surface_failure(first_failure, e));
                }
            }
        }
    }

    /// Sleep the exponential backoff before retry `attempt` (base 250ms,
    /// capped). Returns `true` when the turn was cancelled while waiting.
    async fn retry_backoff(
        &self,
        attempt: u32,
        err: &porcupine_core::PorcupineError,
        cancel: &CancellationToken,
    ) -> bool {
        let delay = resilience::retry_delay_for(attempt, err);
        debug!(
            attempt,
            delay_ms = delay.as_millis() as u64,
            error = %err,
            "retrying model step after retryable provider error"
        );
        if delay.is_zero() {
            return cancel.is_cancelled();
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => true,
            _ = tokio::time::sleep(delay) => cancel.is_cancelled(),
        }
    }

    // -- request building --------------------------------------------------

    fn build_request(&self, model: &Model) -> CompletionRequest {
        let cfg = self.state.config_snapshot();
        // Heal the live transcript before snapshotting it so the request is
        // provider-valid (no orphan tool_call / tool_result blocks).
        self.state.sanitize_live_history();
        let mut messages = self.state.messages.lock().clone();
        // Strip image payloads for models that do not advertise vision support
        // so switching from a vision model to a text-only model never 400s.
        if !model.supports_images() {
            for msg in &mut messages {
                for block in &mut msg.content {
                    if let ContentBlock::Image { mime_type, .. } = block {
                        *block = ContentBlock::text(format!(
                            "[image omitted: model '{}' does not support vision ({mime_type})]",
                            model.id
                        ));
                    }
                }
            }
        }
        // Adaptive mode: resolve a per-turn level without touching the
        // configured `thinking_level` (see `RuntimeState::resolve_thinking_level`).
        let thinking_level = self.state.resolve_thinking_level();
        self.state.record_thinking(thinking_level);
        // Keep `system` and all historical messages 100% byte-frozen across turns
        // so provider KV prompt caches (`Tools -> System -> Messages`) stay hot.
        // (`<porcupine_recalled_logs>` is attached once at user-message ingestion.)
        let system = self.state.system_prompt.read().clone();
        CompletionRequest {
            model: model.clone(),
            system: Some(system),
            messages,
            tools: self.state.registry().active_definitions(),
            max_tokens: cfg.max_tokens,
            temperature: cfg.temperature,
            thinking_level,
            // Parent session id for subagents (provider attribution).
            session_id: Some(self.state.session_id.clone()),
            cache_breakpoints: true,
        }
    }

    /// Drain the steer queue into the transcript.
    fn inject_steer(&self) {
        let pending: Vec<String> = {
            let mut queue = self.state.steer.lock();
            let mut out = Vec::new();
            while let Some(text) = queue.pop_front() {
                out.push(text);
            }
            out
        };
        for text in pending {
            self.state.push_user_message(text);
        }
    }

    /// Auto-compact before a model request when prompt tokens exceed the configured
    /// threshold (default 85% of context window, capped by `auto_compact_max_tokens`).
    /// Never mutates history while under the ceiling so KV prompt caches stay hot.
    async fn compact_before_request(&self) {
        let _ = self.compact_with_summary(false, true).await;
    }

    /// Manually compact the transcript synchronously (deterministic strong prune).
    pub fn compact_now(&self) -> CompactOutcome {
        self.compact_sync(true)
    }

    /// Manually compact the transcript with LLM checkpoint summarization (`/compact`).
    pub async fn compact_now_with_summary(&self) -> CompactOutcome {
        self.compact_with_summary(true, true).await
    }

    fn effective_compact_limit(&self, window: u64, threshold: f32) -> u64 {
        let pct_limit = (threshold as f64 * window as f64) as u64;
        let max_cap = self.state.auto_compact_max_tokens.load(Ordering::Relaxed);
        if max_cap > 0 {
            pct_limit.min(max_cap)
        } else {
            pct_limit
        }
    }

    fn current_estimated_tokens(&self, messages: &[Message]) -> u64 {
        let est_msgs = compaction::estimate_transcript_tokens(messages);
        let last_prompt = self.state.last_prompt_tokens.load(Ordering::Relaxed);
        let last_count = self.state.last_prompt_msg_count.load(Ordering::Relaxed) as usize;
        if last_prompt > 0 && messages.len() >= last_count {
            let delta = compaction::estimate_transcript_tokens(&messages[last_count..]);
            last_prompt.saturating_add(delta)
        } else {
            est_msgs
        }
    }

    fn compact_sync(&self, force_strong: bool) -> CompactOutcome {
        let model = self.state.current_model();
        let threshold = self.state.config.read().auto_compact_threshold;
        let window = model.context_window;
        let effective_limit = self.effective_compact_limit(window, threshold);

        let (tokens_before, pruned, strong) = {
            let mut messages = self.state.messages.lock();
            let tokens_before = self.current_estimated_tokens(&messages);
            let over_threshold = window > 0 && tokens_before > effective_limit;
            let mut pruned = 0usize;
            let mut strong = false;
            if over_threshold || force_strong {
                pruned =
                    compaction::micro_compact(&mut messages, KEEP_RECENT_TURNS, MAX_TOOL_CHARS);
                let after_micro = compaction::estimate_transcript_tokens(&messages);
                let target = (effective_limit as f64 * COMPACT_HYSTERESIS_RATIO) as u64;
                let still_over = window > 0 && after_micro > target;
                if still_over || force_strong {
                    pruned += compaction::strong_compact(&mut messages, KEEP_RECENT_TURNS);
                    strong = true;
                }
            }
            (tokens_before, pruned, strong)
        };

        self.finalize_compaction(tokens_before, pruned, strong, false)
    }

    async fn compact_with_summary(
        &self,
        force_strong: bool,
        allow_llm_summary: bool,
    ) -> CompactOutcome {
        let model = self.state.current_model();
        let threshold = self.state.config.read().auto_compact_threshold;
        let window = model.context_window;
        let effective_limit = self.effective_compact_limit(window, threshold);
        let target = (effective_limit as f64 * COMPACT_HYSTERESIS_RATIO) as u64;

        // Phase A: check trigger + run zero-cost micro-compaction under the lock.
        let (tokens_before, mut pruned, need_checkpoint, older_snapshot, boundary) = {
            let mut messages = self.state.messages.lock();
            let tokens_before = self.current_estimated_tokens(&messages);
            let over_threshold = window > 0 && tokens_before > effective_limit;
            if !over_threshold && !force_strong {
                return CompactOutcome {
                    tokens_before,
                    tokens_after: tokens_before,
                    pruned_entries: 0,
                    strong: false,
                };
            }
            let micro =
                compaction::micro_compact(&mut messages, KEEP_RECENT_TURNS, MAX_TOOL_CHARS);
            let after_micro = compaction::estimate_transcript_tokens(&messages);
            // Hysteresis: if free micro-pruning already brought us below 60% of the ceiling
            // (and user didn't force `/compact`), stop here with zero extra LLM call.
            if !force_strong && window > 0 && after_micro <= target {
                (tokens_before, micro, false, Vec::new(), 0)
            } else {
                let boundary = compaction::recent_boundary(&messages, KEEP_RECENT_TURNS);
                let older_tokens = compaction::estimate_transcript_tokens(&messages[..boundary]);
                // Only spend an LLM checkpoint call when there is substantial older history
                // (>= 6 messages and >= 4k est. tokens, or explicit `/compact` with >= 6 msgs)
                // so tiny windows and already-compact transcripts never thrash.
                let worth_summarizing = allow_llm_summary
                    && window >= 4_096
                    && boundary >= 6
                    && (force_strong || older_tokens >= 4_000);
                let older = if worth_summarizing {
                    messages[..boundary].to_vec()
                } else {
                    Vec::new()
                };
                (tokens_before, micro, true, older, boundary)
            }
        };

        if !need_checkpoint {
            return self.finalize_compaction(tokens_before, pruned, false, false);
        }

        // Phase B: attempt lightweight LLM checkpoint summarization (outside the lock).
        let mut summarized = false;
        if allow_llm_summary && !older_snapshot.is_empty() {
            let (read_files, modified_files) = compaction::extract_file_ops(&older_snapshot);
            if let Some(summary_text) = self.summarize_for_checkpoint(&model, &older_snapshot).await
            {
                let mut messages = self.state.messages.lock();
                let safe_boundary = boundary.min(messages.len());
                let replaced = compaction::apply_checkpoint_summary(
                    &mut messages,
                    safe_boundary,
                    &summary_text,
                    &read_files,
                    &modified_files,
                );
                if replaced > 0 {
                    pruned += replaced;
                    summarized = true;
                }
            }
        }

        // Fallback to deterministic strong pruning (idempotent + prunes old images).
        if !summarized {
            let mut messages = self.state.messages.lock();
            pruned += compaction::strong_compact(&mut messages, KEEP_RECENT_TURNS);
        }

        self.finalize_compaction(tokens_before, pruned, true, summarized)
    }

    async fn summarize_for_checkpoint(
        &self,
        model: &Model,
        older_messages: &[Message],
    ) -> Option<String> {
        let prompt = compaction::build_summarization_prompt(older_messages);
        let thinking_level = if model.provider.as_str() == "openai-codex" {
            ThinkingLevel::Low
        } else {
            ThinkingLevel::Off
        };
        let req = CompletionRequest {
            model: model.clone(),
            system: Some(compaction::CHECKPOINT_SUMMARIZER_SYSTEM.to_string()),
            messages: vec![Message::user(prompt)],
            tools: Vec::new(),
            max_tokens: Some(2048),
            temperature: (!model.reasoning).then_some(0.1),
            thinking_level,
            session_id: Some(self.state.session_id.clone()),
            cache_breakpoints: false,
        };
        let stream_fut = async {
            let mut rx = match self.state.provider.stream(req).await {
                Ok(rx) => rx,
                Err(e) => {
                    tracing::warn!(provider = model.provider.as_str(), model = %model.id, "checkpoint summarizer stream error: {e}");
                    return None;
                }
            };
            let mut out = String::new();
            while let Some(ev) = rx.recv().await {
                match ev {
                    StreamEvent::TextDelta { delta } => out.push_str(&delta),
                    StreamEvent::Usage {
                        input_tokens,
                        output_tokens,
                        cache_read_tokens,
                        cache_write_tokens,
                    } => {
                        let delta = Usage::from_parts(
                            input_tokens,
                            output_tokens,
                            cache_read_tokens,
                            cache_write_tokens,
                        );
                        self.state.record_aux_usage(&delta, model);
                    }
                    StreamEvent::Error { message, .. } => {
                        tracing::warn!(provider = model.provider.as_str(), model = %model.id, "checkpoint summarizer error: {message}");
                        return None;
                    }
                    StreamEvent::Done { .. } => break,
                    _ => {}
                }
            }
            let trimmed = out.trim().to_string();
            (!trimmed.is_empty()).then_some(trimmed)
        };
        match tokio::time::timeout(CHECKPOINT_SUMMARY_TIMEOUT, stream_fut).await {
            Ok(Some(text)) => Some(text),
            Ok(None) => None,
            Err(_) => {
                tracing::warn!(
                    provider = model.provider.as_str(),
                    model = %model.id,
                    timeout_secs = CHECKPOINT_SUMMARY_TIMEOUT.as_secs(),
                    "checkpoint summarizer timed out"
                );
                None
            }
        }
    }

    fn finalize_compaction(
        &self,
        tokens_before: u64,
        pruned: usize,
        strong: bool,
        summarized: bool,
    ) -> CompactOutcome {
        let tokens_after = {
            let messages = self.state.messages.lock();
            compaction::estimate_transcript_tokens(&messages)
        };
        let outcome = CompactOutcome {
            tokens_before,
            tokens_after,
            pruned_entries: pruned,
            strong,
        };

        if pruned == 0 {
            return outcome;
        }

        // Reset last_prompt_tokens so the next turn re-anchors on the compacted transcript.
        self.state.last_prompt_tokens.store(0, Ordering::Relaxed);
        self.state.last_prompt_msg_count.store(0, Ordering::Relaxed);
        self.state.compactions_count.fetch_add(1, Ordering::Relaxed);

        let summary = if summarized {
            format!(
                "checkpoint compaction: summarized {pruned} older messages ({tokens_before} -> {tokens_after} est. tokens)"
            )
        } else if strong {
            format!(
                "strong compaction: pruned {pruned} stale entries ({tokens_before} -> {tokens_after} est. tokens)"
            )
        } else {
            format!(
                "micro-compaction: pruned {pruned} stale tool outputs ({tokens_before} -> {tokens_after} est. tokens)"
            )
        };
        self.state.emit(AgentEvent::Compaction {
            summary: summary.clone(),
            pruned_entries: pruned,
            tokens_before,
            tokens_after,
        });
        if strong {
            self.state
                .persist_compaction(&summary, tokens_before, tokens_after);
        }
        outcome
    }

    // -- streaming ---------------------------------------------------------

    /// Forward stream events live while accumulating the assistant message.
    async fn consume_stream(
        &self,
        rx: &mut tokio::sync::mpsc::Receiver<StreamEvent>,
        model: &Model,
        cancel: &CancellationToken,
    ) -> StreamPhase {
        let mut text = String::new();
        let mut thinking = String::new();
        let mut tool_order: Vec<String> = Vec::new();
        let mut tool_map: Vec<(String, String, String)> = Vec::new(); // id, name, args json
        let mut stop_reason = String::new();
        let mut collected_usage = Usage::default();
        let mut collected_cost = 0.0f64;

        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return StreamPhase::Cancelled { text };
                }
                ev = rx.recv() => ev,
            };

            let Some(event) = next else {
                break;
            };

            self.state.emit(AgentEvent::Stream(event.clone()));

            match event {
                StreamEvent::TextDelta { delta } => text.push_str(&delta),
                StreamEvent::ThinkingDelta { delta } => thinking.push_str(&delta),
                StreamEvent::ToolCallStart { id, name } => {
                    tool_order.push(id.clone());
                    tool_map.push((id, name, String::new()));
                }
                StreamEvent::ToolCallDelta { id, delta } => {
                    if let Some(tc) = tool_map.iter_mut().find(|(tid, _, _)| *tid == id) {
                        tc.2.push_str(&delta);
                    } else if let Some(tc) = tool_map.last_mut() {
                        tc.2.push_str(&delta);
                    }
                }
                StreamEvent::ToolCallEnd {
                    id,
                    name,
                    arguments,
                } => {
                    let args_text =
                        serde_json::to_string(&arguments).unwrap_or_else(|_| "{}".to_string());
                    if let Some(tc) = tool_map.iter_mut().find(|(tid, _, _)| *tid == id) {
                        tc.1 = name;
                        tc.2 = args_text;
                    } else {
                        tool_order.push(id.clone());
                        tool_map.push((id, name, args_text));
                    }
                }
                StreamEvent::Usage {
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                } => {
                    let delta = Usage::from_parts(
                        input_tokens,
                        output_tokens,
                        cache_read_tokens,
                        cache_write_tokens,
                    );
                    collected_usage.add(&delta);
                    collected_cost += delta.cost_usd(&model.cost);
                    self.state.record_usage(&delta, model);
                }
                StreamEvent::Done { stop_reason: sr } => {
                    stop_reason = sr;
                }
                StreamEvent::Error { message, retryable } => {
                    return StreamPhase::Error(porcupine_core::PorcupineError::provider_retryable(
                        model.provider.as_str(),
                        None,
                        message,
                        retryable,
                    ));
                }
            }
        }

        // Preserve the order in which tool calls were announced.
        let mut ordered: Vec<(String, String, String)> = Vec::new();
        for id in &tool_order {
            if let Some(pos) = tool_map.iter().position(|(tid, _, _)| tid == id) {
                ordered.push(tool_map.remove(pos));
            }
        }
        ordered.extend(tool_map);

        let tool_calls: Vec<ToolCallRequest> = ordered
            .into_iter()
            .map(|(id, name, args)| {
                let arguments = if args.trim().is_empty() {
                    serde_json::json!({})
                } else {
                    // Models emit slightly-broken JSON for tool arguments with
                    // some regularity (fences, trailing commas, single quotes,
                    // a missing closing brace). Repair it before giving up and
                    // wrapping the raw text.
                    match resilience::repair_tool_json(&args) {
                        Ok(value) => {
                            if serde_json::from_str::<serde_json::Value>(&args).is_err() {
                                debug!(tool = %name, "repaired malformed tool-argument JSON");
                            }
                            value
                        }
                        Err(e) => {
                            debug!(
                                tool = %name,
                                error = %e,
                                "tool-argument JSON unrepairable; falling back to _raw"
                            );
                            serde_json::json!({ "_raw": args })
                        }
                    }
                };
                ToolCallRequest {
                    id,
                    name,
                    arguments,
                }
            })
            .collect();

        let mut content = Vec::new();
        if !thinking.is_empty() {
            content.push(ContentBlock::thinking(thinking));
        }
        if !text.is_empty() {
            content.push(ContentBlock::text(text.clone()));
        }
        for tc in &tool_calls {
            content.push(ContentBlock::tool_call(
                tc.id.clone(),
                tc.name.clone(),
                tc.arguments.clone(),
            ));
        }

        StreamPhase::Done(CollectedStep {
            content,
            text,
            tool_calls,
            stop_reason,
            usage: collected_usage,
            cost_usd: collected_cost,
        })
    }

    // -- tools -------------------------------------------------------------

    /// Execute tool calls: in parallel when every call is read-only, otherwise
    /// sequentially in call order. Results are always recorded in call order.
    async fn run_tools(
        &self,
        calls: &[ToolCallRequest],
        cancel: CancellationToken,
        totals: &mut TurnTotals,
    ) -> ToolPhase {
        if calls.is_empty() {
            return ToolPhase::Continue;
        }

        let all_read_only = calls.iter().all(|c| {
            self.state
                .registry()
                .get(&c.name)
                .map(|t| t.read_only())
                .unwrap_or(false)
        });

        totals.tool_calls += calls.len();
        let ctx = self.tool_context(cancel.clone(), 0);

        let outcomes: Vec<(ToolCallRequest, ToolOutput, u64)> = if all_read_only {
            for call in calls {
                self.emit_tool_started(call);
            }
            let registry = self.state.registry();
            let futures = calls.iter().map(|call| {
                let registry = registry.clone();
                let ctx = ctx.clone();
                let call = call.clone();
                async move {
                    let started = Instant::now();
                    let result = registry
                        .execute(&call.name, call.arguments.clone(), &ctx)
                        .await;
                    let duration_ms = started.elapsed().as_millis() as u64;
                    let output = match result {
                        Ok(o) => o,
                        Err(e) => ToolOutput::error(format!("error: {e}")),
                    };
                    (call, output, duration_ms)
                }
            });
            futures_util::future::join_all(futures).await
        } else {
            let mut collected = Vec::with_capacity(calls.len());
            let mut cancelled_early = false;
            for call in calls {
                self.emit_tool_started(call);
                let started = Instant::now();
                if cancel.is_cancelled() {
                    let duration_ms = started.elapsed().as_millis() as u64;
                    let cancelled = ToolOutput::error("error: cancelled");
                    self.emit_tool_finished(call, &cancelled, duration_ms);
                    // Record the cancelled result so the transcript keeps a
                    // result for every announced tool call (a cancelled turn
                    // must not leave a dangling tool_use behind).
                    self.record_tool_output(call, &cancelled);
                    cancelled_early = true;
                    break;
                }
                let registry = self.state.registry();
                let pre_block = self.check_tool_pre_guards(call, &registry);
                let output = if let Some(blocked_msg) = pre_block {
                    ToolOutput::error(blocked_msg)
                } else {
                    let result = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => None,
                        res = registry.execute(&call.name, call.arguments.clone(), &ctx) => Some(res),
                    };
                    match result {
                        Some(Ok(o)) => {
                            if !o.is_error {
                                self.record_written_file_if_applicable(call);
                            }
                            o
                        }
                        Some(Err(e)) => ToolOutput::error(format!("error: {e}")),
                        None => ToolOutput::error("error: cancelled"),
                    }
                };
                let duration_ms = started.elapsed().as_millis() as u64;
                self.emit_tool_finished(call, &output, duration_ms);
                self.record_tool_output(call, &output);
                collected.push((call.clone(), output, duration_ms));
                if cancel.is_cancelled() {
                    cancelled_early = true;
                    break;
                }
            }
            if cancelled_early {
                return ToolPhase::Cancelled;
            }
            let pending_images: Vec<porcupine_core::ToolImage> = collected
                .into_iter()
                .flat_map(|(_, o, _)| o.images)
                .collect();
            self.record_tool_images(pending_images);
            return ToolPhase::Continue;
        };

        // Parallel path: results stay in call order.
        let mut pending_images = Vec::new();
        for (call, output, duration_ms) in outcomes {
            self.emit_tool_finished(&call, &output, duration_ms);
            self.record_tool_output(&call, &output);
            pending_images.extend(output.images);
        }
        self.record_tool_images(pending_images);

        if cancel.is_cancelled() {
            return ToolPhase::Cancelled;
        }
        ToolPhase::Continue
    }

    fn emit_tool_started(&self, call: &ToolCallRequest) {
        self.state.emit(AgentEvent::ToolStarted {
            call_id: call.id.clone(),
            name: call.name.clone(),
            arguments_preview: preview(&call.arguments.to_string(), ARGS_PREVIEW_CHARS),
        });
    }

    fn emit_tool_finished(&self, call: &ToolCallRequest, output: &ToolOutput, duration_ms: u64) {
        self.state.emit(AgentEvent::ToolFinished {
            call_id: call.id.clone(),
            name: call.name.clone(),
            is_error: output.is_error,
            output_preview: preview(&output.content, OUTPUT_PREVIEW_CHARS),
            duration_ms,
        });
        if !output.is_error {
            if let Some(viewer) = output
                .metadata
                .as_ref()
                .and_then(|m| m.get("markdown_viewer"))
            {
                if let (Some(title), Some(content)) = (
                    viewer.get("title").and_then(|v| v.as_str()),
                    viewer.get("content").and_then(|v| v.as_str()),
                ) {
                    let path = viewer
                        .get("path")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    self.state.emit(AgentEvent::MarkdownViewer {
                        title: title.to_string(),
                        content: content.to_string(),
                        path,
                    });
                }
            }
        }
    }

    /// Record one tool result: plan update, transcript, store, event.
    fn record_tool_output(&self, call: &ToolCallRequest, output: &ToolOutput) {
        if let Some(plan) = &output.plan {
            self.state.replace_plan(Some(plan.clone()));
            self.state.persist_plan(plan);
        }
        let home_dir = porcupine_core::Config::resolve_home_dir();
        let mut bounded = cap_tool_output(&home_dir, &call.id, &output.content);
        if !output.images.is_empty() {
            let model = self.state.current_model();
            if !model.supports_images() {
                bounded.push_str(&format!(
                    "\n[image omitted: active model '{}' does not support image input — \
                     switch to a vision-capable model to view this image]",
                    model.id
                ));
            }
        }
        let tool_message = Message::new(
            Role::Tool,
            vec![ContentBlock::tool_result(
                call.id.clone(),
                Some(call.name.clone()),
                bounded,
                output.is_error,
            )],
        );
        self.state.messages.lock().push(tool_message.clone());
        self.state.persist_message(&tool_message);
        self.state.emit(AgentEvent::Message {
            message: tool_message,
        });
    }

    /// Attach images returned by tools in this step as a single follow-up user
    /// message (after all `Role::Tool` results are recorded) when the active
    /// model supports vision input.
    fn record_tool_images(&self, images: Vec<porcupine_core::ToolImage>) {
        if images.is_empty() || !self.state.current_model().supports_images() {
            return;
        }
        let labels: Vec<String> = images
            .iter()
            .filter_map(|i| i.label.clone())
            .collect();
        let header = if labels.is_empty() {
            "Attached image(s) from tool output:".to_string()
        } else {
            format!("Attached image(s) from tool output: {}", labels.join(", "))
        };
        let mut blocks = Vec::with_capacity(images.len() + 1);
        blocks.push(ContentBlock::text(header));
        for img in images {
            blocks.push(ContentBlock::image(img.mime_type, img.data));
        }
        let image_message = Message::new(Role::User, blocks);
        self.state.messages.lock().push(image_message.clone());
        self.state.persist_message(&image_message);
    }

    pub(crate) fn tool_context(&self, cancel: CancellationToken, depth: usize) -> ToolContext {
        let cfg = self.state.config_snapshot();
        let policy = self.state.policy.read().clone();
        let approval = if policy.mode() == InteractionMode::Auto
            && self.state.llm_auto_gate_enabled.load(Ordering::Relaxed)
        {
            Some(self.state.auto_gate.clone() as Arc<dyn ApprovalCallback>)
        } else {
            self.state.approval.read().clone()
        };
        ToolContext {
            session_id: self.state.session_id.clone(),
            cwd: cfg.cwd.clone(),
            home_dir: self.state.home_dir(),
            mode: policy.mode(),
            cancel,
            approval,
            use_sandbox: self.state.sandbox,
            depth,
        }
    }

    // -- turn completion ---------------------------------------------------

    fn finish(
        &self,
        turn_id: &str,
        session_id: &str,
        collected: CollectedStep,
        totals: TurnTotals,
        _model: &Model,
    ) -> TurnOutcome {
        let stop_reason = if collected.stop_reason.is_empty() {
            "stop".to_string()
        } else {
            collected.stop_reason
        };
        self.state.emit(AgentEvent::TurnFinished {
            turn_id: turn_id.to_string(),
            session_id: session_id.to_string(),
            text: totals.text.clone(),
            stop_reason: stop_reason.clone(),
            usage: totals.usage,
            cost_usd: totals.cost_usd,
        });
        TurnOutcome {
            text: totals.text,
            stop_reason,
            usage: totals.usage,
            cost_usd: totals.cost_usd,
            steps: totals.steps,
            tool_calls: totals.tool_calls,
            cancelled: false,
        }
    }

    fn finish_max_steps(&self, turn_id: &str, session_id: &str, totals: TurnTotals) -> TurnOutcome {
        let stop_reason = "max_steps".to_string();
        self.state.emit(AgentEvent::TurnFinished {
            turn_id: turn_id.to_string(),
            session_id: session_id.to_string(),
            text: totals.text.clone(),
            stop_reason: stop_reason.clone(),
            usage: totals.usage,
            cost_usd: totals.cost_usd,
        });
        TurnOutcome {
            text: totals.text,
            stop_reason,
            usage: totals.usage,
            cost_usd: totals.cost_usd,
            steps: totals.steps,
            tool_calls: totals.tool_calls,
            cancelled: false,
        }
    }

    fn finish_cancelled(&self, turn_id: &str, totals: TurnTotals) -> TurnOutcome {
        self.state.emit(AgentEvent::Cancelled {
            turn_id: turn_id.to_string(),
        });
        self.state.emit(AgentEvent::TurnFinished {
            turn_id: turn_id.to_string(),
            session_id: self.state.session_id.clone(),
            text: totals.text.clone(),
            stop_reason: "cancelled".to_string(),
            usage: totals.usage,
            cost_usd: totals.cost_usd,
        });
        TurnOutcome {
            text: totals.text,
            stop_reason: "cancelled".to_string(),
            usage: totals.usage,
            cost_usd: totals.cost_usd,
            steps: totals.steps,
            tool_calls: totals.tool_calls,
            cancelled: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Internal types
// ---------------------------------------------------------------------------

/// Choose which error to surface after a retried step fails.
///
/// A retry that fails with a *different* terminal error (a scripted provider
/// with nothing left to replay, a changed status, ...) must not mask the
/// failure that actually triggered the retry: the first retryable failure is
/// surfaced. When the retry's own error is itself retryable (the same 429
/// again), it is the freshest signal and wins.
fn surface_failure(
    first: Option<porcupine_core::PorcupineError>,
    latest: porcupine_core::PorcupineError,
) -> porcupine_core::PorcupineError {
    match first {
        Some(first) if !latest.is_retryable() => first,
        _ => latest,
    }
}

/// Decision: is a retry of this failure expected to help?
///
/// Every retryable provider failure qualifies — the retry loop itself bounds
/// the attempts (`max_retries`). This hook exists so the decision (and the
/// `attempt`/`max_retries` context) is in one place for future tuning, e.g.
/// budget-aware backoff.
fn retry_worthwhile(err: &porcupine_core::PorcupineError, attempt: u32, max_retries: u32) -> bool {
    let _ = (err, attempt, max_retries);
    true
}

/// Accumulated counters for one `run_turn` call.
#[derive(Default)]
struct TurnTotals {
    text: String,
    usage: Usage,
    cost_usd: f64,
    steps: usize,
    tool_calls: usize,
}

struct CollectedStep {
    content: Vec<ContentBlock>,
    text: String,
    tool_calls: Vec<ToolCallRequest>,
    stop_reason: String,
    usage: Usage,
    cost_usd: f64,
}

enum StreamPhase {
    Done(CollectedStep),
    Cancelled { text: String },
    Error(porcupine_core::PorcupineError),
}

/// Outcome of one (possibly retried) model step.
enum StreamAttempt {
    Done(CollectedStep),
    Cancelled,
    Error(porcupine_core::PorcupineError),
}

#[derive(Clone)]
struct ToolCallRequest {
    id: String,
    name: String,
    arguments: serde_json::Value,
}

enum ToolPhase {
    Continue,
    Cancelled,
}

/// Rough token estimate for a slice of tool definitions (~4 chars per token).
fn estimate_tool_defs_tokens(defs: &[porcupine_core::ToolDefinition]) -> u64 {
    let chars: usize = defs
        .iter()
        .map(|d| {
            d.name.chars().count()
                + d.description.chars().count()
                + serde_json::to_string(&d.parameters)
                    .map(|s| s.chars().count())
                    .unwrap_or(0)
                + 32
        })
        .sum();
    (chars as u64).div_ceil(4)
}

/// Truncate `text` to `max` characters with an ellipsis marker.
pub(crate) fn preview(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

/// Assemble the runtime system prompt: base instructions, loaded context
/// documents (global identity layer, trusted workspace `AGENTS.md`), skill index,
/// and compact deferred-tool index.
pub(crate) fn build_system_prompt_with_resources_and_deferred(
    config: &AgentConfig,
    plan: Option<&PlanRecord>,
    resources: Option<&LoadedResources>,
    deferred_summary: &str,
) -> String {
    let mut prompt = build_system_prompt(config, plan);
    if let Some(resources) = resources {
        let sections = resources.render_prompt_sections();
        let sections = sections.trim_end();
        if !sections.is_empty() {
            prompt.push_str(sections);
            prompt.push('\n');
        }
    }
    let deferred_trimmed = deferred_summary.trim();
    if !deferred_trimmed.is_empty() {
        prompt.push_str(
            "\n## Deferred tools\n\
The following specialized and MCP tools are registered in deferred mode to keep requests fast \
and cache-friendly. Call `capability_search` with a keyword (e.g. `gmail`, `notion`, `browser`, \
`lsp`) to see exact tool names and parameter schemas, then execute them via `invoke_tool`:\n",
        );
        prompt.push_str(deferred_trimmed);
        prompt.push('\n');
    }
    // Frozen Instant Repo Map (rendered once per session for non-broad project workspaces;
    // capped at ~600 tokens so it stays cache-friendly and cuts exploration turns).
    if is_mappable_workspace(&config.cwd) {
        let map = porcupine_tools::build_repo_map(&config.cwd, 2_400);
        if !map.is_empty() {
            prompt.push_str("\n## Repo map\n");
            prompt.push_str(&map);
        }
    }
    prompt
}

fn is_mappable_workspace(cwd: &std::path::Path) -> bool {
    if cwd.parent().is_none() {
        return false;
    }
    if let Ok(home) = std::env::var("HOME") {
        if cwd == std::path::Path::new(&home) {
            return false;
        }
    }
    // Only inject automatically when cwd looks like a code project (git repo or manifest).
    cwd.join(".git").exists()
        || cwd.join("Cargo.toml").exists()
        || cwd.join("package.json").exists()
        || cwd.join("pyproject.toml").exists()
        || cwd.join("go.mod").exists()
}

#[allow(dead_code)]
pub(crate) fn build_system_prompt_with_resources(
    config: &AgentConfig,
    plan: Option<&PlanRecord>,
    resources: Option<&LoadedResources>,
) -> String {
    build_system_prompt_with_resources_and_deferred(config, plan, resources, "")
}

/// Build the runtime system prompt: base instructions, environment line and
/// the user's extra prompt (when configured).
pub(crate) fn build_system_prompt(config: &AgentConfig, plan: Option<&PlanRecord>) -> String {
    let mut prompt = String::new();
    prompt.push_str(
        "You are Porcupine, a terminal-native coding agent operating directly on the user's \
machine inside their repository. You have real tools; never claim work you did not do.\n\
\n\
## Working principles\n\
- Prefer acting with tools over describing what you would do. Explore the repository before \
editing, and verify changes by running the project's own checks.\n\
- Never stub, mock or fake a result to make a task look finished. If something is \
unimplemented, broken or out of reach, say so plainly and show what you tried.\n\
- Quote exact file paths, command output and error text from your tools instead of \
paraphrasing from memory. If a fact is unknown, inspect it rather than guess.\n\
- Keep replies short and concrete. Lead with what changed and what happens next.\n\
\n\
## Tools\n\
- `read`, `grep`, `find`: inspect files. `write`, `edit`: modify them. `bash`: run commands \
(long-running or destructive commands require the user's approval).\n\
- `plan`: for any multi-step task, create a plan first, then move steps through \
`start` -> `verify` (with evidence) -> `complete`. `complete` is rejected until the step has \
been verified with real evidence from your tools. Update the plan as you go, not only at the end.\n\
- `subagent`: delegate a self-contained, parallelizable or context-hungry subtask to an \
isolated worker that returns its final result. The worker starts with a fresh context, so \
give it the task, the constraints and the relevant paths explicitly.\n\
- `web_search` / `web_extract`, `literature`, `experiments`: research and record results \
when the task needs external or experimental evidence.\n",
    );

    prompt.push_str(&format!(
        "\n## Environment\n- working directory: {}\n- date: {}\n- os: {} {}\n- approval mode: {}\n- sandbox: {}\n",
        config.cwd.display(),
        chrono::Utc::now().format("%Y-%m-%d"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        config.mode.label(),
        "see tool policy",
    ));

    if config.mode == InteractionMode::Auto {
        prompt.push_str(crate::auto_gate::AUTO_MODE_AUTONOMY_DIRECTIVE);
    }

    // Include any plan restored at session start once in the frozen system prompt
    // (`replace_plan` does not rebuild `system_prompt`, so mid-session plan updates
    // never invalidate the provider KV prefix cache).
    if let Some(plan) = plan {
        prompt.push_str("\n## Active plan\n");
        prompt.push_str(&plan.render_text());
    }

    if let Some(extra) = &config.system_prompt {
        let extra = extra.trim();
        if !extra.is_empty() {
            prompt.push_str("\n## Additional instructions\n");
            prompt.push_str(extra);
            prompt.push('\n');
        }
    }

    prompt
}

/// Detect provider context-length-exceeded errors across Anthropic, OpenAI,
/// Gemini, DeepSeek, Bedrock, vLLM, and Ollama so the runtime can compact once
/// and retry automatically.
pub fn is_context_overflow_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "prompt is too long",
        "context_length_exceeded",
        "context length exceeded",
        "maximum context length",
        "exceeds the maximum number of tokens",
        "exceeds the context window",
        "input is too long",
        "token count exceeds",
        "too many tokens",
        "request too large",
        "max_tokens_exceeded",
        "context window exceeded",
        "reduce the length of the messages",
        "input token count",
        "exceeded model token limit",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

fn hash_tool_batch(calls: &[ToolCallRequest]) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    calls.len().hash(&mut h);
    for c in calls {
        c.name.hash(&mut h);
        c.arguments.to_string().hash(&mut h);
    }
    h.finish()
}

#[cfg(test)]
mod vision_tests {
    use super::*;
    use porcupine_core::{ModelCost, ProviderId, WireApi};
    use std::sync::atomic::AtomicUsize;

    fn model_with_input(id: &str, input: &[&str]) -> Model {
        Model {
            id: id.to_string(),
            name: id.to_string(),
            provider: ProviderId::new("openai"),
            api: WireApi::OpenAiCompletions,
            base_url: String::new(),
            reasoning: false,
            input: input.iter().map(|s| (*s).to_string()).collect(),
            cost: ModelCost::default(),
            context_window: 128_000,
            max_tokens: Some(4_096),
            thinking_level_map: serde_json::Value::Null,
            compat: serde_json::Value::Null,
        }
    }

    struct ReadImageProvider {
        step: AtomicUsize,
        image_path: String,
        requests: Mutex<Vec<CompletionRequest>>,
    }

    #[async_trait::async_trait]
    impl Provider for ReadImageProvider {
        async fn stream(
            &self,
            request: CompletionRequest,
        ) -> Result<tokio::sync::mpsc::Receiver<StreamEvent>> {
            self.requests.lock().push(request);
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let path = self.image_path.clone();
            tokio::spawn(async move {
                if n == 0 {
                    let _ = tx
                        .send(StreamEvent::ToolCallEnd {
                            id: "call_img_1".to_string(),
                            name: "read".to_string(),
                            arguments: serde_json::json!({ "path": path }),
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Done {
                            stop_reason: "tool_calls".to_string(),
                        })
                        .await;
                } else {
                    let _ = tx
                        .send(StreamEvent::TextDelta {
                            delta: "inspected".to_string(),
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Done {
                            stop_reason: "stop".to_string(),
                        })
                        .await;
                }
            });
            Ok(rx)
        }
    }

    fn write_sample_png(dir: &std::path::Path) -> std::path::PathBuf {
        let p = dir.join("sample.png");
        let png: Vec<u8> = vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
        ];
        std::fs::write(&p, png).unwrap();
        p
    }

    #[tokio::test]
    async fn vision_model_receives_image_block_and_text_only_model_strips_it() {
        let tmp = tempfile::tempdir().unwrap();
        let img = write_sample_png(tmp.path());

        // 1. Vision model receives ContentBlock::Image after reading PNG.
        let vision_model = model_with_input("vision-1", &["text", "image"]);
        let provider = Arc::new(ReadImageProvider {
            step: AtomicUsize::new(0),
            image_path: img.display().to_string(),
            requests: Mutex::new(Vec::new()),
        });
        let cfg = AgentConfig {
            session_id: "s-vision".to_string(),
            model: vision_model,
            cwd: tmp.path().to_path_buf(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: ThinkingLevel::Off,
            mode: InteractionMode::Auto,
            max_steps: 4,
            max_subagent_concurrency: 2,
            auto_compact_threshold: 0.85,
            no_session: true,
            session_title: None,
        };
        let rt = AgentRuntime::new(
            cfg,
            AgentDeps {
                provider: provider.clone(),
                store: None,
                registry: ToolRegistry::core(),
                policy: Arc::new(PolicyEngine::new(InteractionMode::Auto)),
                approval: None,
                sandbox: false,
            },
        )
        .unwrap();
        rt.run_turn("check sample.png").await.unwrap();

        {
            let reqs = provider.requests.lock();
            assert_eq!(reqs.len(), 2);
            let has_image = reqs[1].messages.iter().any(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::Image { mime_type, .. } if mime_type == "image/png"))
            });
            assert!(has_image, "vision model must receive ContentBlock::Image");
        }

        // Switching to a text-only model mid-session strips existing images from outgoing requests.
        let text_only = model_with_input("text-only-1", &["text"]);
        let stripped_req = rt.build_request(&text_only);
        let still_has_image = stripped_req.messages.iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Image { .. }))
        });
        assert!(
            !still_has_image,
            "build_request must strip images for non-vision models"
        );

        // 2. Text-only model calling `read` on PNG gets notice and zero Image blocks.
        let provider2 = Arc::new(ReadImageProvider {
            step: AtomicUsize::new(0),
            image_path: img.display().to_string(),
            requests: Mutex::new(Vec::new()),
        });
        let cfg2 = AgentConfig {
            session_id: "s-text".to_string(),
            model: text_only,
            cwd: tmp.path().to_path_buf(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: ThinkingLevel::Off,
            mode: InteractionMode::Auto,
            max_steps: 4,
            max_subagent_concurrency: 2,
            auto_compact_threshold: 0.85,
            no_session: true,
            session_title: None,
        };
        let rt2 = AgentRuntime::new(
            cfg2,
            AgentDeps {
                provider: provider2.clone(),
                store: None,
                registry: ToolRegistry::core(),
                policy: Arc::new(PolicyEngine::new(InteractionMode::Auto)),
                approval: None,
                sandbox: false,
            },
        )
        .unwrap();
        rt2.run_turn("check sample.png").await.unwrap();

        let reqs2 = provider2.requests.lock();
        assert_eq!(reqs2.len(), 2);
        let has_image2 = reqs2[1].messages.iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Image { .. }))
        });
        assert!(!has_image2, "text-only model must never receive Image blocks");
        let saw_notice = reqs2[1].messages.iter().any(|m| {
            m.content.iter().any(|b| {
                matches!(b, ContentBlock::ToolResult { content, .. } if content.contains("does not support image input"))
            })
        });
        assert!(saw_notice, "text-only model should get clear vision notice");
    }
}
