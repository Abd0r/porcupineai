//! End-to-end tests for the agent runtime driven by a scripted mock provider.

use porcupine_agent::{AgentConfig, AgentDeps, AgentRuntime};
use porcupine_core::{
    AgentEvent, ApprovalCallback, ApprovalDecision, ApprovalRequest, CompletionRequest,
    ContentBlock, InteractionMode, Message, Model, ModelCost, PlanRecord, PlanStepStatus,
    PorcupineError, Provider, Result, Role, StreamEvent, SubagentStatus, ThinkingLevel,
    ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait, Usage, WireApi,
};
use porcupine_sandbox::PolicyEngine;
use porcupine_storage::SessionStore;
use porcupine_tools::ToolRegistry;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// Mock provider
// ---------------------------------------------------------------------------

/// One scripted response: a list of `StreamEvent`s plus an optional delay
/// before the run is emitted and before each event.
#[derive(Clone)]
struct Scripted {
    events: Vec<StreamEvent>,
    /// Delay before the first event (simulates a slow model).
    startup_delay: Duration,
    /// Delay between events.
    gap: Duration,
    /// Fail the `stream()` call itself instead of emitting events.
    fail_call: Option<PorcupineError>,
}

impl Scripted {
    fn events(events: Vec<StreamEvent>) -> Self {
        Self {
            events,
            startup_delay: Duration::ZERO,
            gap: Duration::ZERO,
            fail_call: None,
        }
    }

    fn text(text: &str) -> Self {
        Self::events(vec![
            StreamEvent::TextDelta {
                delta: text.to_string(),
            },
            StreamEvent::Done {
                stop_reason: "end_turn".to_string(),
            },
        ])
    }

    fn with_gap(mut self, gap: Duration) -> Self {
        self.gap = gap;
        self
    }

    fn with_startup_delay(mut self, delay: Duration) -> Self {
        self.startup_delay = delay;
        self
    }

    fn failing(err: PorcupineError) -> Self {
        Self {
            events: Vec::new(),
            startup_delay: Duration::ZERO,
            gap: Duration::ZERO,
            fail_call: Some(err),
        }
    }
}

#[derive(Default)]
struct MockState {
    queue: VecDeque<Scripted>,
    requests: Vec<CompletionRequest>,
}

/// Provider that replays a queue of scripted responses, one per request, and
/// records every request it receives.
#[derive(Clone, Default)]
struct MockProvider {
    state: Arc<Mutex<MockState>>,
}

impl MockProvider {
    fn new(script: Vec<Scripted>) -> Self {
        Self {
            state: Arc::new(Mutex::new(MockState {
                queue: script.into_iter().collect(),
                requests: Vec::new(),
            })),
        }
    }

    fn requests(&self) -> Vec<CompletionRequest> {
        self.state.lock().unwrap().requests.clone()
    }

    fn request_count(&self) -> usize {
        self.state.lock().unwrap().requests.len()
    }
}

#[async_trait::async_trait]
impl Provider for MockProvider {
    async fn stream(&self, request: CompletionRequest) -> Result<mpsc::Receiver<StreamEvent>> {
        let scripted = {
            let mut st = self.state.lock().unwrap();
            st.requests.push(request);
            st.queue.pop_front()
        };
        let Some(scripted) = scripted else {
            return Err(PorcupineError::provider(
                "mock",
                None,
                "mock provider has no scripted response left",
            ));
        };
        if let Some(err) = scripted.fail_call {
            return Err(err);
        }

        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            if !scripted.startup_delay.is_zero() {
                tokio::time::sleep(scripted.startup_delay).await;
            }
            for event in scripted.events {
                if !scripted.gap.is_zero() {
                    tokio::time::sleep(scripted.gap).await;
                }
                if tx.send(event).await.is_err() {
                    // Receiver dropped (turn cancelled): stop streaming.
                    return;
                }
            }
        });
        Ok(rx)
    }

    fn name(&self) -> &str {
        "mock"
    }
}

// ---------------------------------------------------------------------------
// Test fixtures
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
        cost: ModelCost {
            input: 1000.0,
            output: 2000.0,
            ..Default::default()
        },
        context_window: 200_000,
        max_tokens: Some(4096),
        thinking_level_map: serde_json::Value::Null,
        compat: serde_json::Value::Null,
    }
}

fn config(dir: &std::path::Path, session_id: &str) -> AgentConfig {
    AgentConfig {
        session_id: session_id.to_string(),
        model: model(),
        cwd: dir.to_path_buf(),
        system_prompt: None,
        max_tokens: Some(2048),
        temperature: None,
        thinking_level: ThinkingLevel::Medium,
        mode: InteractionMode::Auto,
        max_steps: 8,
        max_subagent_concurrency: 2,
        auto_compact_threshold: 0.85,
        no_session: false,
        session_title: Some("test session".to_string()),
    }
}

fn temp_store() -> (tempfile::TempDir, Arc<SessionStore>) {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("sessions.db");
    let store = SessionStore::open(&path).expect("open store");
    (dir, Arc::new(store))
}

// -- a deterministic read-only tool and a mutating tool ---------------------

struct EchoTool {
    risk: ToolRisk,
    /// When set, the tool blocks on this notify until released, letting tests
    /// cancel mid-tool.
    gate: Option<Arc<tokio::sync::Notify>>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl EchoTool {
    fn new(risk: ToolRisk) -> Self {
        Self {
            risk,
            gate: None,
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn gated(risk: ToolRisk) -> Self {
        Self {
            risk,
            gate: Some(Arc::new(tokio::sync::Notify::new())),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait::async_trait]
impl ToolTrait for EchoTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "echo".to_string(),
            description: "Echo back its argument".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            }),
            risk: self.risk,
            category: "test".to_string(),
        }
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> std::result::Result<ToolOutput, PorcupineError> {
        let text = args
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        self.calls.lock().unwrap().push(text.clone());
        if let Some(gate) = &self.gate {
            tokio::select! {
                _ = gate.notified() => {}
                _ = ctx.cancel.cancelled() => {
                    return Ok(ToolOutput::error("error: cancelled"));
                }
            }
        }
        Ok(ToolOutput::ok(format!("echo:{text}")))
    }

    fn read_only(&self) -> bool {
        self.risk.is_read_only()
    }
}

/// A registry stuffed with a single `echo` tool.
fn registry_with_echo(risk: ToolRisk) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(EchoTool::new(risk)));
    reg
}

/// A registry with the core tools (including the stateful `plan` tool) plus
/// the deterministic `echo` tool.
fn registry_with_plan_and_echo() -> ToolRegistry {
    let mut reg = ToolRegistry::core();
    reg.register(Arc::new(EchoTool::new(ToolRisk::ReadOnly)));
    reg
}

fn tool_call_events(id: &str, name: &str, args: serde_json::Value) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCallStart {
            id: id.to_string(),
            name: name.to_string(),
        },
        StreamEvent::ToolCallEnd {
            id: id.to_string(),
            name: name.to_string(),
            arguments: args,
        },
        StreamEvent::Done {
            stop_reason: "tool_use".to_string(),
        },
    ]
}

/// Text plus the terminal `Done` event.
fn text_plus_done(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta {
            delta: text.to_string(),
        },
        StreamEvent::Done {
            stop_reason: "end_turn".to_string(),
        },
    ]
}

fn usage_event(input: u64, output: u64) -> StreamEvent {
    StreamEvent::Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    }
}

fn collect_events(rx: &mut tokio::sync::broadcast::Receiver<AgentEvent>) -> Vec<AgentEvent> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

// ---------------------------------------------------------------------------
// 1. Multi-turn tool loop with the plan tool
// ---------------------------------------------------------------------------

#[tokio::test]
async fn multi_turn_tool_loop_with_plan_tool() {
    let (dir_guard, store) = temp_store();
    let dir = dir_guard.path().to_path_buf();

    let plan_args = serde_json::json!({
        "action": "create",
        "goal": "Ship the feature",
        "objective": "green tests",
        "steps": ["write code", "run tests"]
    });

    let mut step_one = vec![usage_event(1000, 300)];
    step_one.extend(tool_call_events("call-1", "plan", plan_args));
    let mut step_two = vec![usage_event(1500, 400)];
    step_two.extend(text_plus_done(
        "All done: the feature ships and tests are green.",
    ));

    let provider = MockProvider::new(vec![Scripted::events(step_one), Scripted::events(step_two)]);

    let deps = AgentDeps {
        provider: Arc::new(provider.clone()),
        store: Some(store.clone()),
        registry: registry_with_plan_and_echo(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Auto)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(config(&dir, "sess-multi"), deps).expect("runtime");
    let mut events = runtime.subscribe();

    let outcome = runtime.run_turn("ship the feature").await.expect("turn ok");
    assert!(!outcome.cancelled);
    assert_eq!(outcome.stop_reason, "end_turn");
    assert_eq!(outcome.tool_calls, 1);
    assert_eq!(outcome.steps, 2);
    assert!(outcome.text.contains("All done"), "{}", outcome.text);
    assert!(outcome.usage.total_tokens() > 0);

    // Events: TurnStarted, PlanUpdated, ToolStarted/Finished, TurnFinished.
    let evs = collect_events(&mut events);
    let mut saw_turn_started = false;
    let mut saw_plan_updated = false;
    let mut saw_tool_started = false;
    let mut saw_tool_finished = false;
    let mut saw_turn_finished = false;
    let mut saw_stream = false;
    for ev in &evs {
        match ev {
            AgentEvent::TurnStarted { .. } => saw_turn_started = true,
            AgentEvent::Stream(_) => saw_stream = true,
            AgentEvent::PlanUpdated { plan } => {
                saw_plan_updated = true;
                assert_eq!(plan.goal, "Ship the feature");
            }
            AgentEvent::ToolStarted { name, .. } => {
                assert_eq!(name, "plan");
                saw_tool_started = true;
            }
            AgentEvent::ToolFinished { is_error, .. } => {
                assert!(!is_error);
                saw_tool_finished = true;
            }
            AgentEvent::TurnFinished { text, .. } => {
                assert!(text.contains("All done"));
                saw_turn_finished = true;
            }
            _ => {}
        }
    }
    assert!(saw_turn_started && saw_stream && saw_plan_updated);
    assert!(saw_tool_started && saw_tool_finished && saw_turn_finished);

    // Plan state is live and persisted.
    let plan = runtime.plan().expect("plan present");
    assert_eq!(plan.goal, "Ship the feature");
    assert_eq!(plan.steps.len(), 2);
    assert_eq!(plan.steps[0].status, PlanStepStatus::Pending);
    assert_eq!(
        store.latest_plan("sess-multi").unwrap().unwrap().goal,
        "Ship the feature"
    );

    // Transcript: user, assistant(tool call), tool result, assistant(final).
    let messages = runtime.messages();
    assert_eq!(
        messages.len(),
        4,
        "expected 4 messages, got {}",
        messages.len()
    );
    assert_eq!(messages[0].role, Role::User);
    assert_eq!(messages[0].text(), "ship the feature");
    assert_eq!(messages[1].role, Role::Assistant);
    assert!(messages[1].has_tool_calls());
    assert_eq!(messages[2].role, Role::Tool);
    match &messages[2].content[0] {
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "call-1");
            assert!(!*is_error);
            assert!(content.contains("PLAN"), "{content}");
        }
        other => panic!("expected tool result, got {other:?}"),
    }
    assert_eq!(messages[3].role, Role::Assistant);
    assert!(messages[3].text().contains("All done"));

    // Persistence: the store holds the same transcript.
    let stored = store.messages("sess-multi").unwrap();
    assert_eq!(stored.len(), 4);
    assert_eq!(stored[0].text(), "ship the feature");
    assert!(stored[3].text().contains("All done"));

    // Second request saw the assistant tool call and the tool result.
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].messages.len(), 3);
    assert!(requests[1].tools.iter().any(|t| t.name == "plan"));
    assert!(requests[1].system.as_ref().unwrap().contains("Porcupine"));
    assert_eq!(requests[0].session_id.as_deref(), Some("sess-multi"));

    // Usage accumulated across both model calls.
    assert_eq!(runtime.usage().total_tokens(), outcome.usage.total_tokens());
    assert!(runtime.cost_usd() > 0.0);
}

// ---------------------------------------------------------------------------
// 2. Provider error handling
// ---------------------------------------------------------------------------

#[tokio::test]
async fn provider_error_surfaces_as_error_event_and_err() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(vec![Scripted::failing(PorcupineError::provider(
        "mock",
        Some(500),
        "upstream exploded",
    ))]);

    let deps = AgentDeps {
        provider: Arc::new(provider),
        store: None,
        registry: ToolRegistry::new(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(config(dir.path(), "sess-err"), deps).unwrap();
    let mut events = runtime.subscribe();

    let err = runtime
        .run_turn("hello")
        .await
        .expect_err("turn should fail");
    assert!(matches!(err, PorcupineError::Provider { .. }), "{err:?}");

    let evs = collect_events(&mut events);
    assert!(
        evs.iter().any(|e| matches!(e, AgentEvent::Error { fatal: true, message } if message.contains("upstream exploded"))),
        "expected fatal error event, got {evs:?}"
    );
    // No TurnFinished for a fatal provider error.
    assert!(!evs
        .iter()
        .any(|e| matches!(e, AgentEvent::TurnFinished { .. })));
}

#[tokio::test]
async fn mid_stream_error_event_is_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(vec![Scripted::events(vec![
        StreamEvent::TextDelta {
            delta: "partial ".to_string(),
        },
        StreamEvent::Error {
            message: "connection reset".to_string(),
            retryable: true,
        },
    ])]);

    let deps = AgentDeps {
        provider: Arc::new(provider),
        store: None,
        registry: ToolRegistry::new(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(config(dir.path(), "sess-err2"), deps).unwrap();
    let mut events = runtime.subscribe();

    let err = runtime.run_turn("hi").await.expect_err("stream error");
    assert!(err.is_retryable(), "{err:?}");
    let evs = collect_events(&mut events);
    assert!(evs
        .iter()
        .any(|e| matches!(e, AgentEvent::Error { fatal: true, .. })));
}

// ---------------------------------------------------------------------------
// 3. Cancellation mid-stream and mid-tool
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cancel_mid_stream_returns_cancelled_outcome() {
    let dir = tempfile::tempdir().unwrap();
    // A slow stream: many deltas with a gap so we can cancel midway.
    let mut stream_events = vec![StreamEvent::TextDelta {
        delta: "alpha ".to_string(),
    }];
    for _ in 0..50 {
        stream_events.push(StreamEvent::TextDelta {
            delta: "beta ".to_string(),
        });
    }
    stream_events.push(StreamEvent::Done {
        stop_reason: "end_turn".to_string(),
    });
    let provider = MockProvider::new(vec![
        Scripted::events(stream_events).with_gap(Duration::from_millis(10))
    ]);

    let deps = AgentDeps {
        provider: Arc::new(provider),
        store: None,
        registry: ToolRegistry::new(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(config(dir.path(), "sess-cancel-stream"), deps).unwrap();
    let mut events = runtime.subscribe();

    let rt = runtime.clone();
    let handle = tokio::spawn(async move { rt.run_turn("stream forever").await });
    // Wait until some text has arrived, then cancel.
    tokio::time::sleep(Duration::from_millis(60)).await;
    runtime.cancel_token().cancel();

    let outcome = handle.await.unwrap().expect("cancelled turn is Ok");
    assert!(outcome.cancelled, "outcome should be cancelled");
    assert_eq!(outcome.stop_reason, "cancelled");
    assert!(
        outcome.text.starts_with("alpha"),
        "partial text kept: {}",
        outcome.text
    );

    let evs = collect_events(&mut events);
    assert!(evs
        .iter()
        .any(|e| matches!(e, AgentEvent::Cancelled { .. })));
    assert!(evs.iter().any(
        |e| matches!(e, AgentEvent::TurnFinished { stop_reason, .. } if stop_reason == "cancelled")
    ));
}

#[tokio::test]
async fn cancel_mid_tool_returns_cancelled_and_marks_result() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(vec![Scripted::events(tool_call_events(
        "call-1",
        "echo",
        serde_json::json!({"text": "slow"}),
    ))]);

    // Gated, mutating tool => sequential path (cancel-aware).
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(EchoTool::gated(ToolRisk::Mutating)));

    let deps = AgentDeps {
        provider: Arc::new(provider),
        store: None,
        registry: reg,
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(config(dir.path(), "sess-cancel-tool"), deps).unwrap();
    let mut events = runtime.subscribe();

    let rt = runtime.clone();
    let handle = tokio::spawn(async move { rt.run_turn("run the slow tool").await });
    // Let the tool start and block, then cancel.
    tokio::time::sleep(Duration::from_millis(80)).await;
    runtime.cancel_token().cancel();

    let outcome = handle.await.unwrap().expect("cancelled turn is Ok");
    assert!(outcome.cancelled);
    assert_eq!(outcome.tool_calls, 1);

    let evs = collect_events(&mut events);
    assert!(evs
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolStarted { name, .. } if name == "echo")));
    assert!(evs
        .iter()
        .any(|e| matches!(e, AgentEvent::Cancelled { .. })));
    // The cancelled tool result is recorded as an error in the transcript.
    let messages = runtime.messages();
    let tool_msg = messages
        .iter()
        .find(|m| m.role == Role::Tool)
        .expect("tool message recorded");
    match &tool_msg.content[0] {
        ContentBlock::ToolResult {
            is_error, content, ..
        } => {
            assert!(*is_error, "cancelled tool result is an error");
            assert!(content.contains("cancel"), "{content}");
        }
        other => panic!("expected tool result, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 4. Steering
// ---------------------------------------------------------------------------

#[tokio::test]
async fn steering_is_injected_before_the_next_model_call() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(vec![
        Scripted::events(tool_call_events(
            "call-1",
            "echo",
            serde_json::json!({"text": "probe"}),
        )),
        Scripted::text("final answer after steering"),
    ]);

    let deps = AgentDeps {
        provider: Arc::new(provider.clone()),
        store: None,
        registry: registry_with_echo(ToolRisk::ReadOnly),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(config(dir.path(), "sess-steer"), deps).unwrap();

    // Queue the steer before the turn: it is injected before the next model
    // call (i.e. right before the first request).
    runtime.steer("also check the tests");

    let outcome = runtime.run_turn("first task").await.unwrap();
    assert!(!outcome.cancelled);
    assert_eq!(outcome.text, "final answer after steering");

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    // The first request already includes the steer as a user message.
    let first_user_texts: Vec<String> = requests[0]
        .messages
        .iter()
        .filter(|m| m.role == Role::User)
        .map(|m| m.text())
        .collect();
    assert_eq!(first_user_texts, vec!["first task", "also check the tests"]);

    // And it is part of the runtime transcript.
    let transcript_texts: Vec<String> = runtime
        .messages()
        .iter()
        .filter(|m| m.role == Role::User)
        .map(|m| m.text())
        .collect();
    assert_eq!(transcript_texts, vec!["first task", "also check the tests"]);
}

// ---------------------------------------------------------------------------
// 5. Follow-up cycles
// ---------------------------------------------------------------------------

#[tokio::test]
async fn follow_up_runs_an_extra_cycle_in_the_same_turn() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(vec![
        Scripted::text("first answer"),
        Scripted::text("second answer"),
    ]);

    let deps = AgentDeps {
        provider: Arc::new(provider.clone()),
        store: None,
        registry: ToolRegistry::new(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(config(dir.path(), "sess-follow"), deps).unwrap();
    let mut events = runtime.subscribe();

    runtime.follow_up("now do the extra thing");
    let outcome = runtime.run_turn("do the main thing").await.unwrap();

    assert!(!outcome.cancelled);
    assert_eq!(
        outcome.text, "second answer",
        "final text is the follow-up answer"
    );
    assert_eq!(outcome.steps, 2, "two model cycles");
    assert_eq!(provider.request_count(), 2);

    // The follow-up became a user message in the second request.
    let requests = provider.requests();
    let second_user_texts: Vec<String> = requests[1]
        .messages
        .iter()
        .filter(|m| m.role == Role::User)
        .map(|m| m.text())
        .collect();
    assert_eq!(
        second_user_texts,
        vec!["do the main thing", "now do the extra thing"]
    );

    // Exactly one TurnFinished for the whole turn, at the very end.
    let evs = collect_events(&mut events);
    let finished: Vec<&AgentEvent> = evs
        .iter()
        .filter(|e| matches!(e, AgentEvent::TurnFinished { .. }))
        .collect();
    assert_eq!(finished.len(), 1, "one TurnFinished per turn");
    match finished[0] {
        AgentEvent::TurnFinished { text, .. } => assert_eq!(text, "second answer"),
        _ => unreachable!(),
    }
}

// ---------------------------------------------------------------------------
// 6. Micro-compaction inside the turn loop
// ---------------------------------------------------------------------------

#[tokio::test]
async fn turn_loop_emits_compaction_event_for_stale_tool_output() {
    let dir = tempfile::tempdir().unwrap();
    // 6 cycles of a big tool result, then a final answer: old tool outputs get
    // pruned before the later requests.
    let big = "z".repeat(6000);
    let mut script = Vec::new();
    for i in 0..6 {
        script.push(Scripted::events(tool_call_events(
            &format!("call-{i}"),
            "echo",
            serde_json::json!({"text": big}),
        )));
    }
    script.push(Scripted::text("done after compaction"));
    let provider = MockProvider::new(script);

    let mut cfg = config(dir.path(), "sess-compact");
    cfg.max_steps = 12;
    // Keep the context window tight so the 6 big tool results cross the
    // auto-compact threshold (under-threshold turns preserve prefix cache).
    cfg.model.context_window = 4000;
    let deps = AgentDeps {
        provider: Arc::new(provider),
        store: None,
        registry: registry_with_echo(ToolRisk::ReadOnly),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(cfg, deps).unwrap();
    let mut events = runtime.subscribe();

    let outcome = runtime.run_turn("do many tool calls").await.unwrap();
    assert_eq!(outcome.text, "done after compaction");

    let evs = collect_events(&mut events);
    let compactions: Vec<&AgentEvent> = evs
        .iter()
        .filter(|e| matches!(e, AgentEvent::Compaction { .. }))
        .collect();
    assert!(!compactions.is_empty(), "expected a Compaction event");
    match compactions[0] {
        AgentEvent::Compaction {
            pruned_entries,
            tokens_before,
            tokens_after,
            summary,
        } => {
            assert!(*pruned_entries > 0);
            assert!(tokens_after <= tokens_before);
            assert!(summary.contains("compact"), "{summary}");
        }
        _ => unreachable!(),
    }
    // A pruned marker must exist in the live transcript.
    let has_marker = runtime.messages().iter().any(|m| {
        m.content.iter().any(|b| match b {
            ContentBlock::ToolResult { content, .. } => content.contains("pruned"),
            _ => false,
        })
    });
    assert!(
        has_marker,
        "expected a pruned tool result in the transcript"
    );
}

// ---------------------------------------------------------------------------
// 7. Plan restore from storage on new()
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plan_and_messages_are_restored_from_storage() {
    let (dir_guard, store) = temp_store();
    let dir = dir_guard.path().to_path_buf();
    let session_id = "sess-restore";

    // Seed the store with a session, a message and a plan.
    store
        .create_session_with_id(
            session_id,
            Some("seeded"),
            &dir.to_string_lossy(),
            Some("mock/mock-model"),
        )
        .unwrap();
    store
        .append_message(session_id, &Message::user("seeded user message"))
        .unwrap();
    let mut plan = PlanRecord::new("restored goal", "the objective", &["step one".to_string()]);
    plan.steps[0].status = PlanStepStatus::Active;
    plan.touch();
    store.append_plan(session_id, &plan).unwrap();

    let provider = MockProvider::new(vec![Scripted::text("ack")]);
    let deps = AgentDeps {
        provider: Arc::new(provider.clone()),
        store: Some(store.clone()),
        registry: registry_with_plan_and_echo(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(config(&dir, session_id), deps).unwrap();

    // Messages and plan restored.
    let restored_messages = runtime.messages();
    assert_eq!(restored_messages.len(), 1);
    assert_eq!(restored_messages[0].text(), "seeded user message");

    let restored_plan = runtime.plan().expect("plan restored");
    assert_eq!(restored_plan.goal, "restored goal");
    assert_eq!(restored_plan.steps[0].status, PlanStepStatus::Active);

    // The plan tool also sees the restored plan.
    let snapshot = runtime
        .registry()
        .plan_snapshot()
        .expect("plan tool restored");
    assert_eq!(snapshot.goal, "restored goal");

    // The system prompt carries the active plan for the model.
    runtime.run_turn("continue").await.unwrap();
    let requests = provider.requests();
    assert!(requests[0]
        .system
        .as_ref()
        .unwrap()
        .contains("restored goal"));
    // Restored message is part of the first request.
    assert_eq!(requests[0].messages[0].text(), "seeded user message");
}

// ---------------------------------------------------------------------------
// 8. No-session mode
// ---------------------------------------------------------------------------

#[tokio::test]
async fn no_session_mode_works_without_a_store() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(vec![Scripted::text("no-session answer")]);
    let deps = AgentDeps {
        provider: Arc::new(provider.clone()),
        store: None,
        registry: ToolRegistry::new(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let mut cfg = config(dir.path(), "ephemeral-session");
    cfg.no_session = true;
    cfg.session_title = None;
    let runtime = AgentRuntime::new(cfg, deps).unwrap();

    let outcome = runtime.run_turn("hello ephemeral").await.unwrap();
    assert_eq!(outcome.text, "no-session answer");
    // Transcript only lives in memory.
    assert_eq!(runtime.messages().len(), 2);
    assert_eq!(runtime.session_id(), "ephemeral-session");
    assert_eq!(
        provider.requests()[0].session_id.as_deref(),
        Some("ephemeral-session")
    );
    // No store means `plan()` stays whatever we set.
    runtime.set_plan(None);
    assert!(runtime.plan().is_none());
}

// ---------------------------------------------------------------------------
// 9. Parallel read-only tool execution preserves order
// ---------------------------------------------------------------------------

#[tokio::test]
async fn read_only_tools_run_in_parallel_and_keep_call_order() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(vec![
        Scripted::events(vec![
            StreamEvent::ToolCallStart {
                id: "a".to_string(),
                name: "echo".to_string(),
            },
            StreamEvent::ToolCallEnd {
                id: "a".to_string(),
                name: "echo".to_string(),
                arguments: serde_json::json!({"text": "first"}),
            },
            StreamEvent::ToolCallStart {
                id: "b".to_string(),
                name: "echo".to_string(),
            },
            StreamEvent::ToolCallEnd {
                id: "b".to_string(),
                name: "echo".to_string(),
                arguments: serde_json::json!({"text": "second"}),
            },
            StreamEvent::Done {
                stop_reason: "tool_use".to_string(),
            },
        ]),
        Scripted::text("both done"),
    ]);

    let deps = AgentDeps {
        provider: Arc::new(provider.clone()),
        store: None,
        registry: registry_with_echo(ToolRisk::ReadOnly),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(config(dir.path(), "sess-parallel"), deps).unwrap();

    let outcome = runtime.run_turn("two calls").await.unwrap();
    assert_eq!(outcome.tool_calls, 2);
    assert_eq!(outcome.text, "both done");

    // Tool results recorded in call order a, b.
    let messages = runtime.messages();
    let tool_msgs: Vec<&Message> = messages.iter().filter(|m| m.role == Role::Tool).collect();
    let ids: Vec<String> = messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .filter_map(|m| match &m.content[0] {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } => Some(format!("{tool_call_id}={content}")),
            _ => None,
        })
        .collect();
    assert_eq!(tool_msgs.len(), 2);
    assert_eq!(ids, vec!["a=echo:first", "b=echo:second"]);
}

// ---------------------------------------------------------------------------
// 10. max_steps cap
// ---------------------------------------------------------------------------

#[tokio::test]
async fn max_steps_cap_ends_the_turn_with_a_non_fatal_error() {
    let dir = tempfile::tempdir().unwrap();
    // Every response is a tool call; the loop must stop at max_steps.
    let mut script = Vec::new();
    for i in 0..10 {
        script.push(Scripted::events(tool_call_events(
            &format!("call-{i}"),
            "echo",
            serde_json::json!({"text": "again"}),
        )));
    }
    let provider = MockProvider::new(script);

    let mut cfg = config(dir.path(), "sess-maxsteps");
    cfg.max_steps = 3;
    let deps = AgentDeps {
        provider: Arc::new(provider.clone()),
        store: None,
        registry: registry_with_echo(ToolRisk::ReadOnly),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(cfg, deps).unwrap();
    let mut events = runtime.subscribe();

    let outcome = runtime.run_turn("loop forever").await.unwrap();
    assert_eq!(outcome.stop_reason, "max_steps");
    assert_eq!(outcome.steps, 3);
    assert!(!outcome.cancelled);

    let evs = collect_events(&mut events);
    assert!(evs
        .iter()
        .any(|e| matches!(e, AgentEvent::Error { fatal: false, message } if message.contains("max steps"))));
    assert!(evs.iter().any(
        |e| matches!(e, AgentEvent::TurnFinished { stop_reason, .. } if stop_reason == "max_steps")
    ));
}

// ---------------------------------------------------------------------------
// 11. Approval callback is wired into the tool context
// ---------------------------------------------------------------------------

struct CountingApproval {
    decisions: Mutex<Vec<String>>,
    decision: ApprovalDecision,
}

#[async_trait::async_trait]
impl ApprovalCallback for CountingApproval {
    async fn request_approval(&self, request: ApprovalRequest) -> ApprovalDecision {
        self.decisions.lock().unwrap().push(request.summary);
        self.decision
    }
}

struct ApprovalProbeTool {
    approval_seen: Arc<Mutex<Option<String>>>,
}

#[async_trait::async_trait]
impl ToolTrait for ApprovalProbeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "probe".to_string(),
            description: "Ask the approval callback for a decision".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            risk: ToolRisk::Mutating,
            category: "test".to_string(),
        }
    }

    async fn execute(
        &self,
        _args: serde_json::Value,
        ctx: &ToolContext,
    ) -> std::result::Result<ToolOutput, PorcupineError> {
        let Some(cb) = &ctx.approval else {
            return Ok(ToolOutput::error("no approval callback wired"));
        };
        let decision = cb
            .request_approval(ApprovalRequest {
                tool: "probe".to_string(),
                summary: "probe command".to_string(),
                command: Some("echo probe".to_string()),
                reasons: vec!["test".to_string()],
                risk: Some(ToolRisk::Mutating),
                kind: "bash".to_string(),
            })
            .await;
        *self.approval_seen.lock().unwrap() = Some(format!("{decision:?}"));
        Ok(ToolOutput::ok("approved"))
    }
}

#[tokio::test]
async fn approval_callback_is_reachable_from_tools() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(vec![
        Scripted::events(tool_call_events("call-1", "probe", serde_json::json!({}))),
        Scripted::text("done"),
    ]);

    let seen = Arc::new(Mutex::new(None));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(ApprovalProbeTool {
        approval_seen: seen.clone(),
    }));

    let approval = Arc::new(CountingApproval {
        decisions: Mutex::new(Vec::new()),
        decision: ApprovalDecision::Approve,
    });
    let deps = AgentDeps {
        provider: Arc::new(provider),
        store: None,
        registry: reg,
        policy: Arc::new(PolicyEngine::new(InteractionMode::Ask)),
        approval: Some(approval.clone()),
        sandbox: false,
    };
    let runtime = AgentRuntime::new(config(dir.path(), "sess-approval"), deps).unwrap();

    let outcome = runtime.run_turn("probe it").await.unwrap();
    assert_eq!(outcome.text, "done");
    assert_eq!(
        approval.decisions.lock().unwrap().as_slice(),
        ["probe command"]
    );
    assert_eq!(seen.lock().unwrap().as_deref(), Some("Approve"));
}

// ---------------------------------------------------------------------------
// 12. Subagent lifecycle events + parent session id forwarding
// ---------------------------------------------------------------------------

#[tokio::test]
async fn subagent_tool_emits_lifecycle_events_and_forwards_parent_session_id() {
    let dir = tempfile::tempdir().unwrap();
    // Parent: one subagent tool call, then a final answer. Child: one text turn.
    let provider = MockProvider::new(vec![
        Scripted::events(tool_call_events(
            "call-sub",
            "subagent",
            serde_json::json!({"task": "summarize the README", "name": "reader"}),
        )),
        Scripted::text("subagent says: the README explains the harness."),
        Scripted::text("parent done"),
    ]);

    let deps = AgentDeps {
        provider: Arc::new(provider.clone()),
        store: None,
        registry: registry_with_echo(ToolRisk::ReadOnly),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(config(dir.path(), "sess-parent"), deps).unwrap();
    let mut sub_events = runtime.subagent_events();
    let mut events = runtime.subscribe();

    let outcome = runtime
        .run_turn("delegate the readme summary")
        .await
        .unwrap();
    assert_eq!(outcome.text, "parent done");

    // Collect the subagent lifecycle stream.
    let mut seen_statuses = Vec::new();
    let mut run_ids: Vec<String> = Vec::new();
    while let Ok(info) = sub_events.try_recv() {
        if !run_ids.contains(&info.id) {
            run_ids.push(info.id.clone());
        }
        seen_statuses.push(info.status);
        assert_eq!(info.parent_session_id.as_deref(), Some("sess-parent"));
    }
    assert_eq!(run_ids.len(), 1, "exactly one subagent run");
    assert!(
        seen_statuses.contains(&SubagentStatus::Queued),
        "{seen_statuses:?}"
    );
    assert!(
        seen_statuses.contains(&SubagentStatus::Running),
        "{seen_statuses:?}"
    );
    assert!(
        seen_statuses.contains(&SubagentStatus::Done),
        "{seen_statuses:?}"
    );

    // Snapshot reports the finished run with a result preview.
    let runs = runtime.subagents();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, SubagentStatus::Done);
    assert_eq!(runs[0].name, "reader");
    assert!(runs[0].steps >= 1);
    assert!(runs[0]
        .result_preview
        .as_deref()
        .unwrap_or("")
        .contains("README"));

    // AgentEvent broadcasts also carried subagent updates.
    let evs = collect_events(&mut events);
    assert!(evs
        .iter()
        .any(|e| matches!(e, AgentEvent::SubagentUpdated { .. })));
    assert!(evs
        .iter()
        .any(|e| matches!(e, AgentEvent::SubagentsUpdated { .. })));

    // The child request carried the PARENT session id as session_id.
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].session_id.as_deref(),
        Some("sess-parent"),
        "parent request"
    );
    assert_eq!(
        requests[1].session_id.as_deref(),
        Some("sess-parent"),
        "child request must carry the parent session id"
    );
    // The child's transcript is fresh: it only contains the task as a user message.
    let child_user_texts: Vec<String> = requests[1]
        .messages
        .iter()
        .filter(|m| m.role == Role::User)
        .map(|m| m.text())
        .collect();
    assert_eq!(child_user_texts, vec!["summarize the README"]);
    // The child did NOT receive the parent's conversation.
    assert!(!requests[1]
        .messages
        .iter()
        .any(|m| m.text().contains("delegate the readme summary")));

    // The subagent tool result is in the parent transcript.
    let messages = runtime.messages();
    let tool_result = messages
        .iter()
        .find(|m| m.role == Role::Tool)
        .expect("tool result");
    match &tool_result.content[0] {
        ContentBlock::ToolResult {
            content, is_error, ..
        } => {
            assert!(!*is_error);
            assert!(content.contains("README explains the harness"), "{content}");
        }
        other => panic!("expected tool result, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 13. Subagent concurrency cap
// ---------------------------------------------------------------------------

#[tokio::test]
async fn subagent_concurrency_is_capped() {
    let dir = tempfile::tempdir().unwrap();

    // The parent issues three subagent calls in a row (subagent is not
    // read-only, so they run sequentially). Each child's model call is slow, so
    // if the pool were uncapped we would see three running children at once.
    let provider = MockProvider::new(vec![
        // parent step 1: three subagent calls
        Scripted::events(vec![
            StreamEvent::ToolCallStart {
                id: "s1".to_string(),
                name: "subagent".to_string(),
            },
            StreamEvent::ToolCallEnd {
                id: "s1".to_string(),
                name: "subagent".to_string(),
                arguments: serde_json::json!({"task": "task one"}),
            },
            StreamEvent::ToolCallStart {
                id: "s2".to_string(),
                name: "subagent".to_string(),
            },
            StreamEvent::ToolCallEnd {
                id: "s2".to_string(),
                name: "subagent".to_string(),
                arguments: serde_json::json!({"task": "task two"}),
            },
            StreamEvent::ToolCallStart {
                id: "s3".to_string(),
                name: "subagent".to_string(),
            },
            StreamEvent::ToolCallEnd {
                id: "s3".to_string(),
                name: "subagent".to_string(),
                arguments: serde_json::json!({"task": "task three"}),
            },
            StreamEvent::Done {
                stop_reason: "tool_use".to_string(),
            },
        ]),
        // child answers (3 of them, one per run)
        Scripted::text("child one done").with_startup_delay(Duration::from_millis(30)),
        Scripted::text("child two done").with_startup_delay(Duration::from_millis(30)),
        Scripted::text("child three done").with_startup_delay(Duration::from_millis(30)),
        // parent final
        Scripted::text("parent final"),
    ]);

    let mut cfg = config(dir.path(), "sess-concurrency");
    cfg.max_subagent_concurrency = 2;
    cfg.max_steps = 12;
    let deps = AgentDeps {
        provider: Arc::new(provider.clone()),
        store: None,
        registry: registry_with_echo(ToolRisk::ReadOnly),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(cfg, deps).unwrap();

    let mut sub_events = runtime.subagent_events();
    let outcome = runtime.run_turn("delegate three tasks").await.unwrap();
    assert_eq!(outcome.text, "parent final");

    // All three runs completed.
    let runs = runtime.subagents();
    assert_eq!(runs.len(), 3, "three subagent runs");
    for run in &runs {
        assert_eq!(run.status, SubagentStatus::Done, "{run:?}");
    }

    // Replay the event stream and check that no more than 2 runs were ever
    // simultaneously non-terminal.
    let mut states: std::collections::HashMap<String, SubagentStatus> =
        std::collections::HashMap::new();
    let mut max_concurrent = 0usize;
    while let Ok(info) = sub_events.try_recv() {
        states.insert(info.id.clone(), info.status);
        let active = states.values().filter(|s| s.is_active()).count();
        max_concurrent = max_concurrent.max(active);
    }
    assert!(
        max_concurrent <= 2,
        "concurrency cap 2 exceeded: {max_concurrent} active runs"
    );
}

// ---------------------------------------------------------------------------
// 14. Parent cancellation cancels children
// ---------------------------------------------------------------------------

#[tokio::test]
async fn parent_cancel_cancels_a_running_child() {
    let dir = tempfile::tempdir().unwrap();
    // Parent calls subagent; the child's stream is very slow so we can cancel
    // the parent mid-child.
    let slow_child = Scripted::events(vec![
        StreamEvent::TextDelta {
            delta: "thinking ".to_string(),
        },
        StreamEvent::TextDelta {
            delta: "thinking ".to_string(),
        },
        StreamEvent::TextDelta {
            delta: "thinking ".to_string(),
        },
    ])
    .with_gap(Duration::from_millis(200));

    let provider = MockProvider::new(vec![
        Scripted::events(tool_call_events(
            "call-sub",
            "subagent",
            serde_json::json!({"task": "slow task"}),
        )),
        slow_child,
    ]);

    let deps = AgentDeps {
        provider: Arc::new(provider),
        store: None,
        registry: registry_with_echo(ToolRisk::ReadOnly),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(config(dir.path(), "sess-parent-cancel"), deps).unwrap();

    let rt = runtime.clone();
    let handle = tokio::spawn(async move { rt.run_turn("delegate a slow task").await });
    tokio::time::sleep(Duration::from_millis(120)).await;
    runtime.cancel();

    let outcome = handle
        .await
        .unwrap()
        .expect("parent turn is Ok when cancelled");
    assert!(outcome.cancelled);

    // Cancelling Main Agent must NOT instantly kill a running subagent; the
    // subagent keeps running until explicitly stopped with `kill_subagent`
    // (`/kill @<name>`) or until it finishes on its own.
    let runs = runtime.subagents();
    assert!(!runs.is_empty(), "a run was recorded");
    let run = &runs[0];
    assert_eq!(run.name, "atlas", "first unnamed subagent gets pool name #1");
    assert!(
        run.status == SubagentStatus::Running || run.status == SubagentStatus::Done,
        "child should keep running (not be killed by parent cancel): {run:?}"
    );
    if run.status == SubagentStatus::Running {
        assert!(
            runtime.kill_subagent(&format!("@{}", run.name)),
            "explicit /kill @<name> must cancel the running subagent"
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
        let updated = runtime.subagents();
        assert_eq!(updated[0].status, SubagentStatus::Cancelled);
    }
}

// ---------------------------------------------------------------------------
// 15. Misc accessors
// ---------------------------------------------------------------------------

#[tokio::test]
async fn accessors_and_setters_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(vec![Scripted::text("ok")]);
    let deps = AgentDeps {
        provider: Arc::new(provider.clone()),
        store: None,
        registry: ToolRegistry::new(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(config(dir.path(), "sess-accessors"), deps).unwrap();

    assert_eq!(runtime.session_id(), "sess-accessors");
    assert_eq!(runtime.model().id, "mock-model");
    assert_eq!(runtime.config_snapshot().session_id, "sess-accessors");
    assert!(runtime.registry().contains("subagent"));
    assert!(runtime.events().try_recv().is_err());

    runtime.set_mode(InteractionMode::Ask);
    assert_eq!(runtime.config_snapshot().mode, InteractionMode::Ask);
    runtime.set_thinking_level(ThinkingLevel::High);
    assert_eq!(
        runtime.config_snapshot().thinking_level,
        ThinkingLevel::High
    );
    let mut new_model = model();
    new_model.id = "other-model".to_string();
    runtime.set_model(new_model.clone());
    assert_eq!(runtime.model().id, "other-model");

    runtime.clear_messages();
    assert!(runtime.messages().is_empty());

    // A fresh token exists before any turn, and set_plan broadcasts.
    let _token: CancellationToken = runtime.cancel_token();
    let mut events = runtime.subscribe();
    let plan = PlanRecord::new("manual", "", &["one".to_string()]);
    runtime.set_plan(Some(plan.clone()));
    assert_eq!(runtime.plan().unwrap().goal, "manual");
    let evs = collect_events(&mut events);
    assert!(evs
        .iter()
        .any(|e| matches!(e, AgentEvent::PlanUpdated { plan } if plan.goal == "manual")));
    runtime.set_plan(None);
    assert!(runtime.plan().is_none());
}

#[tokio::test]
async fn config_from_config_defaults() {
    let cfg = porcupine_core::Config {
        cwd: PathBuf::from("/tmp/porcupine-test-cwd"),
        max_agent_steps: 12,
        subagent_concurrency: 5,
        thinking_level: ThinkingLevel::High,
        mode: InteractionMode::Ask,
        system_prompt: Some("be brief".to_string()),
        ..porcupine_core::Config::default()
    };

    let agent_cfg = AgentConfig::from_config(&cfg, model(), "sid".to_string());
    assert_eq!(agent_cfg.session_id, "sid");
    assert_eq!(agent_cfg.cwd, PathBuf::from("/tmp/porcupine-test-cwd"));
    assert_eq!(agent_cfg.max_steps, 12);
    assert_eq!(agent_cfg.max_subagent_concurrency, 5);
    assert_eq!(agent_cfg.thinking_level, ThinkingLevel::High);
    assert_eq!(agent_cfg.mode, InteractionMode::Ask);
    assert_eq!(agent_cfg.system_prompt.as_deref(), Some("be brief"));
    assert!((agent_cfg.auto_compact_threshold - 0.85).abs() < f32::EPSILON);
}

#[tokio::test]
async fn system_prompt_includes_extra_instructions_and_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(vec![Scripted::text("ok")]);
    let deps = AgentDeps {
        provider: Arc::new(provider.clone()),
        store: None,
        registry: ToolRegistry::new(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let mut cfg = config(dir.path(), "sess-prompt");
    cfg.system_prompt = Some("ALWAYS answer in one line".to_string());
    let runtime = AgentRuntime::new(cfg, deps).unwrap();
    runtime.run_turn("hi").await.unwrap();

    let system = provider.requests()[0].system.clone().unwrap();
    assert!(system.contains("ALWAYS answer in one line"), "{system}");
    assert!(
        system.contains(&dir.path().to_string_lossy().to_string()),
        "{system}"
    );
    assert!(system.contains("plan"), "{system}");
    assert!(system.contains("subagent"), "{system}");
    assert!(system.contains("date:"), "{system}");
}

#[tokio::test]
async fn usage_and_cost_accumulate_across_turns() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(vec![
        Scripted::events(vec![
            usage_event(1000, 500),
            StreamEvent::TextDelta {
                delta: "one".to_string(),
            },
            StreamEvent::Done {
                stop_reason: "end_turn".to_string(),
            },
        ]),
        Scripted::events(vec![
            usage_event(2000, 1000),
            StreamEvent::TextDelta {
                delta: "two".to_string(),
            },
            StreamEvent::Done {
                stop_reason: "end_turn".to_string(),
            },
        ]),
    ]);
    let deps = AgentDeps {
        provider: Arc::new(provider),
        store: None,
        registry: ToolRegistry::new(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(config(dir.path(), "sess-usage"), deps).unwrap();
    let mut events = runtime.subscribe();

    runtime.run_turn("first").await.unwrap();
    runtime.run_turn("second").await.unwrap();

    let usage = runtime.usage();
    assert_eq!(usage.input_tokens, 3000);
    assert_eq!(usage.output_tokens, 1500);
    // cost = (3000*1000 + 1500*2000) / 1e6 = 3.0 + 3.0 = 6.0
    assert!(
        (runtime.cost_usd() - 6.0).abs() < 1e-6,
        "{}",
        runtime.cost_usd()
    );

    let evs = collect_events(&mut events);
    let usage_events: Vec<Usage> = evs
        .iter()
        .filter_map(|e| match e {
            AgentEvent::UsageUpdated { usage, model, .. } => {
                assert_eq!(model, "mock/mock-model");
                Some(*usage)
            }
            _ => None,
        })
        .collect();
    assert_eq!(usage_events.len(), 2);
    assert_eq!(usage_events[1].total_tokens(), 4500);
}

// ---------------------------------------------------------------------------
// 16. Subagent depth limit
// ---------------------------------------------------------------------------

#[tokio::test]
async fn nested_subagent_is_refused_at_the_depth_limit() {
    use porcupine_agent::MAX_SUBAGENT_DEPTH;

    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::new(vec![Scripted::text("never used")]);
    let deps = AgentDeps {
        provider: Arc::new(provider),
        store: None,
        registry: registry_with_echo(ToolRisk::ReadOnly),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(config(dir.path(), "sess-depth"), deps).unwrap();

    // Fetch the nested `subagent` tool installed in a child runtime at the
    // deepest allowed level and confirm it refuses to delegate further.
    let tool = runtime
        .registry()
        .get("subagent")
        .expect("subagent tool registered");
    let ctx = ToolContext::new("sess-depth", dir.path()).with_depth(MAX_SUBAGENT_DEPTH);
    let out = tool
        .execute(serde_json::json!({"task": "go deeper"}), &ctx)
        .await
        .expect("execute returns Ok(ToolOutput)");
    assert!(
        out.is_error,
        "depth-limited delegation must be an error output"
    );
    assert!(out.content.contains("depth limit"), "{}", out.content);

    // Missing `task` is a hard argument error.
    let ctx0 = ToolContext::new("sess-depth", dir.path());
    let err = tool
        .execute(serde_json::json!({}), &ctx0)
        .await
        .expect_err("missing task is a tool args error");
    assert!(matches!(err, PorcupineError::ToolArgs { .. }), "{err:?}");
}

// ---------------------------------------------------------------------------
// Context files & skills
// ---------------------------------------------------------------------------

#[tokio::test]
async fn system_prompt_contains_global_context_files_and_skill_index() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(ws.join(".porcupine/skills/deploy")).unwrap();
    std::fs::write(home.join("AGENTS.md"), "GLOBAL-AGENTS-MARKER\n").unwrap();
    std::fs::write(home.join("PERSONALITY.md"), "PERSONALITY-MARKER\n").unwrap();
    std::fs::write(home.join("PROMPT.md"), "PROMPT-MARKER\n").unwrap();
    std::fs::write(ws.join("AGENTS.md"), "UNTRUSTED-WORKSPACE-MARKER\n").unwrap();
    std::fs::write(
        ws.join(".porcupine/skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Ship the release\n---\n1. Run cargo test\n",
    )
    .unwrap();

    let provider = MockProvider::new(vec![Scripted::text("ok")]);
    let deps = AgentDeps {
        provider: Arc::new(provider.clone()),
        store: None,
        registry: ToolRegistry::new(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    std::env::set_var("PORCUPINE_RS_HOME", &home);
    let cfg = config(&ws, "sess-resources");
    let runtime = AgentRuntime::new(cfg, deps).unwrap();
    std::env::remove_var("PORCUPINE_RS_HOME");

    // Global files load, in order, and the skill index lists the disk skill.
    let prompt = runtime.system_prompt();
    let a = prompt
        .find("GLOBAL-AGENTS-MARKER")
        .expect("global AGENTS.md");
    let p = prompt.find("PERSONALITY-MARKER").expect("PERSONALITY.md");
    let m = prompt.find("PROMPT-MARKER").expect("PROMPT.md");
    assert!(a < p && p < m, "{prompt}");
    // The skill lives in the untrusted workspace, so it is NOT indexed yet.
    assert!(!prompt.contains("deploy — Ship the release"), "{prompt}");
    // Workspace AGENTS.md is untrusted and skipped.
    assert!(!prompt.contains("UNTRUSTED-WORKSPACE-MARKER"), "{prompt}");
    assert!(runtime.workspace_context_skipped());
    assert!(!runtime.workspace_trusted());

    runtime.run_turn("hi").await.unwrap();
    let sent = provider.requests()[0].system.clone().unwrap();
    assert!(sent.contains("GLOBAL-AGENTS-MARKER"), "{sent}");
}

#[tokio::test]
async fn trust_reload_injects_workspace_context_and_expands_skill_command() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(ws.join(".porcupine/skills/deploy")).unwrap();
    std::fs::write(ws.join("AGENTS.md"), "TRUSTED-WORKSPACE-MARKER\n").unwrap();
    std::fs::write(
        ws.join(".porcupine/skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Ship the release\n---\n1. Run cargo test\n",
    )
    .unwrap();

    let provider = MockProvider::new(vec![Scripted::text("ok")]);
    let deps = AgentDeps {
        provider: Arc::new(provider),
        store: None,
        registry: ToolRegistry::new(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    std::env::set_var("PORCUPINE_RS_HOME", &home);
    let cfg = config(&ws, "sess-trust");
    let runtime = AgentRuntime::new(cfg, deps).unwrap();
    std::env::remove_var("PORCUPINE_RS_HOME");
    assert!(!runtime.workspace_trusted());
    assert!(!runtime.system_prompt().contains("TRUSTED-WORKSPACE-MARKER"));

    // Simulate `/trust`: persist the canonical workspace path and reload.
    let mut user_cfg = porcupine_core::Config {
        home_dir: home.clone(),
        cwd: ws.clone(),
        ..porcupine_core::Config::default()
    };
    user_cfg
        .trusted_projects
        .push(ws.to_string_lossy().to_string());
    let loaded = runtime.reload_resources(&user_cfg);
    assert!(loaded.workspace_trusted);
    assert!(runtime.workspace_trusted());
    assert!(runtime.system_prompt().contains("TRUSTED-WORKSPACE-MARKER"));
    assert!(runtime
        .system_prompt()
        .contains("deploy — Ship the release"));

    // `/skill:<name> <rest>` expansion.
    let expanded = runtime
        .expand_skill_prompt("/skill:deploy please run it")
        .expect("known skill expands");
    assert!(expanded.contains("1. Run cargo test"), "{expanded}");
    assert!(expanded.contains("please run it"), "{expanded}");
    assert!(runtime.expand_skill_prompt("/skill:nope").is_none());
    assert!(runtime.resolve_skill("deploy").is_some());
}

#[tokio::test]
async fn trust_refresh_also_indexes_disk_skills_in_capability_search() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(ws.join(".porcupine/skills/proj")).unwrap();
    std::fs::write(
        ws.join(".porcupine/skills/proj/SKILL.md"),
        "---\nname: proj-skill\ndescription: Project skill via capability_search\n---\nbody\n",
    )
    .unwrap();

    let provider = MockProvider::new(vec![Scripted::text("ok")]);
    let deps = AgentDeps {
        provider: Arc::new(provider),
        store: None,
        registry: ToolRegistry::core(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    // Reset any disk skills left by earlier tests in this process.
    porcupine_tools::capability::index_disk_skills_globally(&home, None, &[]);
    std::env::set_var("PORCUPINE_RS_HOME", &home);
    let runtime = AgentRuntime::new(config(&ws, "sess-trust-index"), deps).unwrap();
    std::env::remove_var("PORCUPINE_RS_HOME");

    let ctx = ToolContext::new("sess-trust-index", ws.clone());
    let before = runtime
        .registry()
        .execute(
            "capability_search",
            serde_json::json!({"action": "search", "query": "proj-skill"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(before.content.contains("no matches"), "{}", before.content);
    assert!(before.content.contains("proj-skill"), "{}", before.content);

    let mut user_cfg = porcupine_core::Config {
        home_dir: home.clone(),
        cwd: ws.clone(),
        ..porcupine_core::Config::default()
    };
    user_cfg
        .trusted_projects
        .push(ws.to_string_lossy().to_string());
    runtime.refresh_after_trust(&user_cfg);
    assert!(runtime.workspace_trusted());

    let listed = runtime
        .registry()
        .execute(
            "capability_search",
            serde_json::json!({"action": "list", "kind": "skill", "limit": 50}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(
        listed.content.contains("proj-skill"),
        "{}\n---meta: {:?}",
        listed.content,
        listed.metadata
    );
    let after = runtime
        .registry()
        .execute(
            "capability_search",
            serde_json::json!({"action": "search", "query": "proj-skill"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(after.content.contains("proj-skill"), "{}", after.content);
    assert!(after.content.contains("SKILL.md"), "{}", after.content);
}
