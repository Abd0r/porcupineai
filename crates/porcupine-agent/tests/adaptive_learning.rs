//! Integration tests for the adaptive reasoning selector, the learning store
//! and live tool registration (MCP hot-swap) on [`AgentRuntime`].

use porcupine_agent::adaptive;
use porcupine_agent::learning::LearningStore;
use porcupine_agent::{AgentConfig, AgentDeps, AgentRuntime};
use porcupine_core::{
    CompletionRequest, InteractionMode, Model, ModelCost, PorcupineError, Provider, Result,
    StreamEvent, ThinkingLevel, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait,
    WireApi,
};
use porcupine_sandbox::PolicyEngine;
use porcupine_tools::ToolRegistry;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// Mock provider (same shape as `tests/agent_runtime.rs`)
// ---------------------------------------------------------------------------

/// Provider that replays a queue of text responses and records every request
/// it receives, so tests can assert on the thinking level actually sent.
#[derive(Clone, Default)]
struct RecordingProvider {
    queue: Arc<Mutex<VecDeque<String>>>,
    requests: Arc<Mutex<Vec<CompletionRequest>>>,
}

impl RecordingProvider {
    fn new(replies: Vec<&str>) -> Self {
        Self {
            queue: Arc::new(Mutex::new(replies.into_iter().map(String::from).collect())),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn requests(&self) -> Vec<CompletionRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl Provider for RecordingProvider {
    async fn stream(&self, request: CompletionRequest) -> Result<mpsc::Receiver<StreamEvent>> {
        let reply = {
            let mut st = self.requests.lock().unwrap();
            st.push(request);
            self.queue.lock().unwrap().pop_front()
        };
        let Some(reply) = reply else {
            return Err(PorcupineError::provider(
                "mock",
                None,
                "recording provider has no scripted reply left",
            ));
        };
        let (tx, rx) = mpsc::channel(8);
        tokio::spawn(async move {
            let _ = tx.send(StreamEvent::TextDelta { delta: reply }).await;
            let _ = tx
                .send(StreamEvent::Done {
                    stop_reason: "end_turn".to_string(),
                })
                .await;
        });
        Ok(rx)
    }

    fn name(&self) -> &str {
        "mock"
    }
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn model() -> Model {
    Model {
        id: "mock-model".to_string(),
        name: "Mock Model".to_string(),
        provider: "mock".into(),
        api: WireApi::OpenAiCompletions,
        base_url: String::new(),
        reasoning: false,
        input: vec!["text".to_string()],
        cost: ModelCost::default(),
        context_window: 200_000,
        max_tokens: Some(4096),
        thinking_level_map: serde_json::Value::Null,
        compat: serde_json::Value::Null,
    }
}

fn config(dir: &Path, session_id: &str, thinking: ThinkingLevel) -> AgentConfig {
    AgentConfig {
        session_id: session_id.to_string(),
        model: model(),
        cwd: dir.to_path_buf(),
        system_prompt: None,
        max_tokens: Some(2048),
        temperature: None,
        thinking_level: thinking,
        mode: InteractionMode::Auto,
        max_steps: 8,
        max_subagent_concurrency: 2,
        auto_compact_threshold: 0.85,
        no_session: false,
        session_title: Some("adaptive test".to_string()),
    }
}

/// Build a runtime with a recording provider, no store and an empty-ish
/// registry (`ToolRegistry::new()` — the runtime adds the `subagent` tool).
fn runtime_with(
    dir: &Path,
    session_id: &str,
    thinking: ThinkingLevel,
    provider: RecordingProvider,
) -> Arc<AgentRuntime> {
    let deps = AgentDeps {
        provider: Arc::new(provider),
        store: None,
        registry: ToolRegistry::new(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Auto)),
        approval: None,
        sandbox: false,
    };
    AgentRuntime::new(config(dir, session_id, thinking), deps).expect("runtime")
}

/// Dummy tool used to exercise live registration.
struct DummyTool {
    name: &'static str,
}

#[async_trait::async_trait]
impl ToolTrait for DummyTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.to_string(),
            description: "dummy tool for hot-swap tests".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            risk: ToolRisk::ReadOnly,
            category: "test".to_string(),
        }
    }

    async fn execute(
        &self,
        _args: serde_json::Value,
        _ctx: &ToolContext,
    ) -> std::result::Result<ToolOutput, PorcupineError> {
        Ok(ToolOutput::ok("dummy"))
    }

    fn read_only(&self) -> bool {
        true
    }
}

const TRIVIAL_PROMPT: &str = "hi";
const COMPLEX_PROMPT: &str = "Please debug the failing session restore path carefully and \
refactor the storage layer step by step; explain the root cause and propose a migration plan.";

// ---------------------------------------------------------------------------
// Adaptive thinking wired into the turn loop
// ---------------------------------------------------------------------------

#[tokio::test]
async fn adaptive_off_sends_the_configured_level_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = RecordingProvider::new(vec!["ok", "ok"]);
    let runtime = runtime_with(tmp.path(), "s-off", ThinkingLevel::High, provider.clone());
    assert!(!runtime.adaptive_thinking(), "adaptive is off by default");

    runtime.run_turn(TRIVIAL_PROMPT).await.unwrap();
    runtime.run_turn(COMPLEX_PROMPT).await.unwrap();

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.thinking_level, ThinkingLevel::High);
    }
    assert_eq!(runtime.last_effective_thinking(), Some(ThinkingLevel::High));
}

#[tokio::test]
async fn adaptive_on_varies_the_level_between_trivial_and_complex_prompts() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = RecordingProvider::new(vec!["ok", "ok"]);
    let runtime = runtime_with(tmp.path(), "s-on", ThinkingLevel::Medium, provider.clone());
    runtime.set_adaptive_thinking(true);
    assert!(runtime.adaptive_thinking());

    runtime.run_turn(TRIVIAL_PROMPT).await.unwrap();
    let trivial_level_after_turn_one = runtime.last_effective_thinking();
    assert_eq!(
        trivial_level_after_turn_one,
        Some(ThinkingLevel::Low),
        "a greeting resolves to the cheapest enabled level"
    );

    runtime.run_turn(COMPLEX_PROMPT).await.unwrap();
    let complex_level = runtime.last_effective_thinking().expect("level recorded");
    assert_eq!(
        complex_level,
        ThinkingLevel::High,
        "a refactor/debug brief resolves High from the configured Medium (score {:?})",
        adaptive::score_adaptive_thinking(
            COMPLEX_PROMPT,
            runtime.registry().definitions().len(),
            runtime.messages().len(),
        )
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    // Turn one picked Low from a greeting; turn two picked High. (Note: the
    // request carrying turn two's prompt is itself part of the transcript, so
    // its resolved level can differ from the recorded slot — the slot is the
    // authoritative value for each request.)
    assert_eq!(
        requests[1].thinking_level,
        ThinkingLevel::High,
        "the complex turn is classified High from the configured Medium"
    );
    assert_ne!(
        trivial_level_after_turn_one.unwrap(),
        complex_level,
        "adaptive mode must change the thinking level per turn"
    );
    // The process-wide adaptive diagnostic was written by this process's most
    // recent resolution (another test may have resolved later, so only assert
    // it points at one of the adaptive levels).
    let global = adaptive::last_effective_thinking().expect("process diagnostic set");
    assert!(
        adaptive::ADAPTIVE_LEVELS.contains(&global),
        "unexpected process-wide level {global:?}"
    );
}

#[tokio::test]
async fn adaptive_does_not_mutate_the_configured_thinking_level() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = RecordingProvider::new(vec!["ok", "ok"]);
    let runtime = runtime_with(
        tmp.path(),
        "s-immut",
        ThinkingLevel::Medium,
        provider.clone(),
    );
    runtime.set_adaptive_thinking(true);

    runtime.run_turn(COMPLEX_PROMPT).await.unwrap();
    assert_eq!(provider.requests()[0].thinking_level, ThinkingLevel::High);
    // The persisted/config level is untouched.
    assert_eq!(
        runtime.config_snapshot().thinking_level,
        ThinkingLevel::Medium
    );

    // Turning adaptive off restores the fixed level immediately.
    runtime.set_adaptive_thinking(false);
    runtime.run_turn(COMPLEX_PROMPT).await.unwrap();
    assert_eq!(provider.requests()[1].thinking_level, ThinkingLevel::Medium);
    assert_eq!(
        runtime.config_snapshot().thinking_level,
        ThinkingLevel::Medium
    );
}

#[tokio::test]
async fn adaptive_off_after_on_uses_the_fixed_level_again() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = RecordingProvider::new(vec!["ok"]);
    let runtime = runtime_with(tmp.path(), "s-toggle", ThinkingLevel::Low, provider.clone());
    runtime.set_adaptive_thinking(true);
    runtime.set_adaptive_thinking(false);
    assert!(!runtime.adaptive_thinking());

    runtime.run_turn(COMPLEX_PROMPT).await.unwrap();
    assert_eq!(provider.requests()[0].thinking_level, ThinkingLevel::Low);
}

#[tokio::test]
async fn effective_thinking_preview_matches_the_request() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = RecordingProvider::new(vec!["ok"]);
    let runtime = runtime_with(
        tmp.path(),
        "s-preview",
        ThinkingLevel::Medium,
        provider.clone(),
    );

    // Adaptive off: preview is the fixed level.
    assert_eq!(
        runtime.effective_thinking_for_prompt(COMPLEX_PROMPT),
        ThinkingLevel::Medium
    );

    runtime.set_adaptive_thinking(true);
    let preview = runtime.effective_thinking_for_prompt(COMPLEX_PROMPT);
    assert_eq!(preview, ThinkingLevel::High);

    runtime.run_turn(COMPLEX_PROMPT).await.unwrap();
    assert_eq!(provider.requests()[0].thinking_level, preview);
}

#[tokio::test]
async fn adaptive_history_grows_pushing_a_plain_prompt_higher() {
    let tmp = tempfile::tempdir().unwrap();
    // One reply per turn; the transcript grows by two messages per completed
    // turn (user + assistant), so after 10 turns the history is >= 20.
    let replies: Vec<&str> = vec!["ok"; 12];
    let provider = RecordingProvider::new(replies);
    let runtime = runtime_with(tmp.path(), "s-hist", ThinkingLevel::Off, provider.clone());
    runtime.set_adaptive_thinking(true);

    // No keywords at all, so prompt text alone cannot escalate the level.
    // 64 chars (above the short-prompt cut-off), no keyword hits.
    let plain = "Adjust the startup banner wording in the cli so it wraps neatly today.";
    runtime.run_turn(plain).await.unwrap();
    let first_request_level = provider.requests()[0].thinking_level;

    for _ in 0..10 {
        runtime.run_turn(plain).await.unwrap();
    }
    let requests = provider.requests();
    let last_request_level = runtime
        .last_effective_thinking()
        .expect("level recorded for the final turn");
    assert!(
        requests.len() >= 11,
        "expected 11+ requests, got {}",
        requests.len()
    );
    assert!(
        runtime.messages().len() >= adaptive::LONG_HISTORY,
        "expected a long transcript, got {}",
        runtime.messages().len()
    );
    assert_ne!(
        first_request_level, last_request_level,
        "a long transcript must escalate the resolved level \
         ({first_request_level:?} vs {last_request_level:?})"
    );
    // 22 messages >= LONG_HISTORY (20): +1, on top of a zero-signal prompt.
    assert_eq!(last_request_level, ThinkingLevel::Medium);
}

#[tokio::test]
async fn adaptive_counts_registered_tools() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = RecordingProvider::new(vec!["ok", "ok"]);
    let runtime = runtime_with(
        tmp.path(),
        "s-tools",
        ThinkingLevel::Medium,
        provider.clone(),
    );
    runtime.set_adaptive_thinking(true);

    let prompt = "Add a flag to the CLI and document it in the readme please.";
    let before = runtime.effective_thinking_for_prompt(prompt);
    assert_eq!(runtime.registry().definitions().len(), 1, "only subagent");
    assert_eq!(before, ThinkingLevel::Low, "plain prompt, tiny registry");
    let before_score = adaptive::score_adaptive_thinking(prompt, 1, 0).score;

    // Register enough tools to cross the "many tools" threshold.
    for name in [
        "t_one", "t_two", "t_three", "t_four", "t_five", "t_six", "t_seven", "t_eight",
    ] {
        runtime.register_tool(Arc::new(DummyTool { name }));
    }
    let definition_count = runtime.registry().definitions().len();
    assert!(
        definition_count >= adaptive::MANY_TOOLS,
        "expected >= {} tools, got {definition_count}",
        adaptive::MANY_TOOLS
    );

    let after_score = adaptive::score_adaptive_thinking(prompt, definition_count, 0).score;
    assert!(
        after_score > before_score,
        "tool count must raise the score ({before_score} -> {after_score})"
    );
    let after = runtime.effective_thinking_for_prompt(prompt);
    assert_eq!(
        after,
        ThinkingLevel::Medium,
        "a big registry escalates the plain prompt"
    );
    assert_ne!(after, before);

    runtime.run_turn(prompt).await.unwrap();
    assert_eq!(
        runtime.last_effective_thinking(),
        Some(ThinkingLevel::Medium),
        "the turn path sees the live registry too"
    );
}

// ---------------------------------------------------------------------------
// Live tool registration (MCP hot-swap)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn register_tool_updates_the_live_registry_immediately() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = RecordingProvider::new(vec![]);
    let runtime = runtime_with(tmp.path(), "s-reg", ThinkingLevel::Medium, provider.clone());

    assert!(!runtime.registry().contains("mcp_hot_swap"));
    let before = runtime.registry();

    runtime.register_tool(Arc::new(DummyTool {
        name: "mcp_hot_swap",
    }));

    // The live snapshot the runtime hands out already contains the tool...
    assert!(
        runtime.registry().contains("mcp_hot_swap"),
        "register_tool must update the live registry"
    );
    // ... and the definition is visible to the model.
    let defs = runtime.registry().definitions();
    let def = defs
        .iter()
        .find(|d| d.name == "mcp_hot_swap")
        .expect("definition visible");
    assert_eq!(def.risk, ToolRisk::ReadOnly);
    assert!(runtime.registry().get("mcp_hot_swap").is_some());
    // A snapshot taken before the swap is a stale Arc, not corrupted.
    assert!(!before.contains("mcp_hot_swap"));

    // The tool is callable right away.
    let ctx = ToolContext::new("s-reg", tmp.path());
    let output = runtime
        .registry()
        .execute("mcp_hot_swap", serde_json::json!({}), &ctx)
        .await
        .unwrap();
    assert_eq!(output.content, "dummy");
}

#[tokio::test]
async fn register_tool_replaces_an_existing_tool_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = RecordingProvider::new(vec![]);
    let runtime = runtime_with(
        tmp.path(),
        "s-replace",
        ThinkingLevel::Medium,
        provider.clone(),
    );

    runtime.register_tool(Arc::new(DummyTool { name: "swap_me" }));
    let count_after_first = runtime.registry().definitions().len();
    runtime.register_tool(Arc::new(DummyTool { name: "swap_me" }));
    assert_eq!(
        runtime.registry().definitions().len(),
        count_after_first,
        "replacing by name must not duplicate the definition"
    );
    assert!(runtime.registry().contains("swap_me"));
}

#[tokio::test]
async fn register_tools_registers_every_tool() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = RecordingProvider::new(vec![]);
    let runtime = runtime_with(
        tmp.path(),
        "s-bulk",
        ThinkingLevel::Medium,
        provider.clone(),
    );

    let tools: Vec<Arc<dyn ToolTrait>> = (0..3)
        .map(|i| {
            Arc::new(DummyTool {
                name: match i {
                    0 => "bulk_a",
                    1 => "bulk_b",
                    _ => "bulk_c",
                },
            }) as Arc<dyn ToolTrait>
        })
        .collect();
    runtime.register_tools(&tools);
    for name in ["bulk_a", "bulk_b", "bulk_c"] {
        assert!(runtime.registry().contains(name), "missing {name}");
    }
}

#[tokio::test]
async fn a_hot_swapped_tool_is_visible_to_the_next_request() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = RecordingProvider::new(vec!["ok"]);
    let runtime = runtime_with(
        tmp.path(),
        "s-next",
        ThinkingLevel::Medium,
        provider.clone(),
    );

    runtime.register_tool(Arc::new(DummyTool { name: "late_tool" }));
    runtime.run_turn("hello").await.unwrap();

    let request = &provider.requests()[0];
    assert!(
        request.tools.iter().any(|t| t.name == "late_tool"),
        "the tool must be advertised on the next request: {:?}",
        request.tools.iter().map(|t| &t.name).collect::<Vec<_>>()
    );
}

// ---------------------------------------------------------------------------
// Learning store against `$PORCUPINE_RS_HOME`-style layout
// ---------------------------------------------------------------------------

#[test]
fn learning_store_roundtrip_search_and_clear() {
    let tmp = tempfile::tempdir().unwrap();
    let store = LearningStore::new(tmp.path());
    assert_eq!(store.path(), tmp.path().join("memory").join("LEARNING.md"));

    // Missing file: empty, not an error.
    assert!(store.entries().unwrap().is_empty());

    store
        .append(
            "workflow",
            "test-first",
            "Run cargo test before every commit.",
        )
        .unwrap();
    store
        .append("env", "home", "State lives in $PORCUPINE_RS_HOME.")
        .unwrap();

    let entries = store.entries().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].category, "workflow");
    assert_eq!(entries[1].key, "home");

    // Same key replaces in place (no duplicate line).
    store
        .append("env", "home", "State lives in ~/.porcupine-rs.")
        .unwrap();
    let entries = store.entries().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].text, "State lives in ~/.porcupine-rs.");
    let raw = std::fs::read_to_string(store.path()).unwrap();
    assert_eq!(raw.matches("[env:home]").count(), 1, "{raw}");
    assert!(!raw.contains("$PORCUPINE_RS_HOME"), "{raw}");

    // Search is case-insensitive.
    let hits = store.search("CARGO test").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].key, "test-first");

    // Clear removes the entries but keeps the file valid.
    store.clear().unwrap();
    assert!(store.entries().unwrap().is_empty());
    let raw = std::fs::read_to_string(store.path()).unwrap();
    assert!(raw.contains("# LEARNING"), "{raw}");
}

#[test]
fn learning_store_writes_under_a_porcupine_home_layout() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("porcupine-rs-home");
    let store = LearningStore::new(&home);
    store
        .append("stack", "rust", "Verify with cargo clippy -D warnings.")
        .unwrap();
    assert!(home.join("memory").join("LEARNING.md").exists());
    assert_eq!(store.entries().unwrap().len(), 1);
    // A fresh store on the same home sees the same data.
    let reopened = LearningStore::new(&home);
    assert_eq!(reopened.entries().unwrap()[0].key, "rust");
}

// ---------------------------------------------------------------------------
// Adaptive selector: direct contract checks
// ---------------------------------------------------------------------------

#[test]
fn adaptive_levels_are_the_documented_four() {
    assert_eq!(
        adaptive::resolve_adaptive_thinking("", 0, 0),
        ThinkingLevel::Off
    );
    assert_eq!(
        adaptive::resolve_adaptive_thinking("hi", 0, 0),
        ThinkingLevel::Low
    );
    assert_eq!(
        adaptive::resolve_adaptive_thinking("what is the capital of France?", 2, 0),
        ThinkingLevel::Low
    );
    assert_eq!(
        adaptive::resolve_adaptive_thinking(COMPLEX_PROMPT, 2, 0),
        ThinkingLevel::High
    );
    for level in [
        adaptive::resolve_adaptive_thinking("", 100, 100),
        adaptive::resolve_adaptive_thinking("hi", 100, 100),
        adaptive::resolve_adaptive_thinking("some ordinary request text", 100, 100),
        adaptive::resolve_adaptive_thinking(COMPLEX_PROMPT, 100, 100),
    ] {
        assert!(adaptive::ADAPTIVE_LEVELS.contains(&level), "{level:?}");
    }
}

#[test]
fn adaptive_scoring_is_deterministic() {
    let first = adaptive::score_adaptive_thinking(COMPLEX_PROMPT, 6, 25);
    for _ in 0..5 {
        assert_eq!(
            adaptive::score_adaptive_thinking(COMPLEX_PROMPT, 6, 25),
            first
        );
    }
    assert_eq!(first.level, ThinkingLevel::High);
    assert!(first.keyword_hits >= 1);
}
