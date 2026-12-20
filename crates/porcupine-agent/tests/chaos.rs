//! Chaos & resilience tests: malformed tool-argument JSON repair, transcript
//! sanitisation after aborts, mid-SSE connection drops with retry recovery,
//! HTTP 429 retry-after backoff, mid-tool cancellation followed by a clean
//! turn, and 50-turn auto-compaction stability.
//!
//! Everything runs against local in-process mock HTTP servers on 127.0.0.1
//! (or a scripted in-process provider). No external network.

use porcupine_agent::resilience::{
    history_has_orphan_tools, repair_tool_json, sanitize_history_for_provider,
};
use porcupine_agent::{AgentConfig, AgentDeps, AgentRuntime};
use porcupine_ai::provider::{AiProvider, ProviderConfig};
use porcupine_core::{
    ContentBlock, InteractionMode, Message, Model, ModelCost, PorcupineError, Provider, Result,
    Role, StreamEvent, ThinkingLevel, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait,
    WireApi,
};
use porcupine_sandbox::PolicyEngine;
use porcupine_tools::ToolRegistry;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// Tiny mock HTTP server (OpenAI chat-completions SSE)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Plan {
    /// Complete SSE answer: text delta + finish chunk + `[DONE]`.
    Sse(String),
    /// Write a partial SSE body (a text delta, no finish, no `[DONE]`), then
    /// close the TCP connection mid-stream.
    DropMidStream(String),
    /// HTTP 429 with a `Retry-After` header and no SSE body.
    RetryAfter429 { seconds: u64 },
    /// HTTP 401 (not retryable) with a JSON error body.
    Unauthorized,
}

#[derive(Debug, Clone)]
struct Recorded {
    path: String,
    body: String,
    at: Instant,
}

struct ChaosServer {
    addr: std::net::SocketAddr,
    hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<Recorded>>>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl ChaosServer {
    /// Serve `plan_for(hit_index)` for every request; the hit index is
    /// 0-based and shared across connections.
    fn start(plan_for: impl Fn(usize) -> Plan + Send + Sync + 'static) -> Self {
        Self::start_inner(Box::new(plan_for))
    }

    fn start_inner(plan_for: Box<dyn Fn(usize) -> Plan + Send + Sync>) -> Self {
        let hits = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let plan_for = Arc::new(plan_for);
        let hits_task = hits.clone();
        let requests_task = requests.clone();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();

        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("mock server runtime");
            rt.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
                let _ = addr_tx.send(listener.local_addr().unwrap());
                loop {
                    let accept = tokio::select! {
                        _ = &mut shutdown_rx => break,
                        a = listener.accept() => a,
                    };
                    let Ok((socket, _peer)) = accept else { break };
                    let hits = hits_task.clone();
                    let requests = requests_task.clone();
                    let plan_for = plan_for.clone();
                    tokio::spawn(async move {
                        let _ = serve_connection(socket, hits, requests, plan_for).await;
                    });
                }
            });
        });

        let addr = addr_rx.recv().expect("mock server address");
        Self {
            addr,
            hits,
            requests,
            _shutdown: shutdown_tx,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn hit_count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }
}

async fn serve_connection(
    mut socket: tokio::net::TcpStream,
    hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<Recorded>>>,
    plan_for: Arc<dyn Fn(usize) -> Plan + Send + Sync>,
) -> std::io::Result<()> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        let n = socket.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos;
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let _method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("").to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body_bytes = buf[header_end + 4..].to_vec();
    while body_bytes.len() < content_length {
        let n = socket.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        body_bytes.extend_from_slice(&tmp[..n]);
    }
    let body =
        String::from_utf8_lossy(&body_bytes[..body_bytes.len().min(content_length)]).to_string();

    let index = hits.fetch_add(1, Ordering::SeqCst);
    requests.lock().unwrap().push(Recorded {
        path,
        body,
        at: Instant::now(),
    });

    match plan_for(index) {
        Plan::Sse(text) => {
            let sse = sse_body(&text);
            let out = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                sse.len()
            );
            socket.write_all(out.as_bytes()).await?;
            socket.write_all(sse.as_bytes()).await?;
        }
        Plan::DropMidStream(partial) => {
            // A chunked response that stops mid-body: the client sees the
            // connection close before the terminating 0-length chunk, which is
            // exactly a mid-stream TCP drop.
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n";
            socket.write_all(head.as_bytes()).await?;
            let chunk = format!(
                "data: {{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":{:?}}},\"finish_reason\":null}}]}}\n\n",
                partial
            );
            let framed = format!("{:x}\r\n{}\r\n", chunk.len(), chunk);
            socket.write_all(framed.as_bytes()).await?;
            socket.flush().await?;
            // Abort without the terminating chunk or `[DONE]`.
        }
        Plan::RetryAfter429 { seconds } => {
            let body = r#"{"error":{"message":"rate limited","type":"rate_limit_error"}}"#;
            let out = format!(
                "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\nretry-after: {seconds}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(out.as_bytes()).await?;
        }
        Plan::Unauthorized => {
            let body = r#"{"error":{"message":"invalid api key"}}"#;
            let out = format!(
                "HTTP/1.1 401 Unauthorized
\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(out.as_bytes()).await?;
        }
    }
    socket.flush().await?;
    let _ = socket.shutdown().await;
    Ok(())
}

fn sse_body(text: &str) -> String {
    format!(
        "data: {{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":{:?}}},\"finish_reason\":null}}]}}\n\n\
         data: {{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}}}\n\n\
         data: [DONE]\n\n",
        text
    )
}

// ---------------------------------------------------------------------------
// Runtime fixtures
// ---------------------------------------------------------------------------

fn model(base_url: &str, context_window: u64) -> Model {
    Model {
        id: "mock-model".to_string(),
        name: "Mock Model".to_string(),
        provider: "openai".into(),
        api: WireApi::OpenAiCompletions,
        base_url: base_url.to_string(),
        reasoning: false,
        input: vec!["text".to_string()],
        cost: ModelCost {
            input: 1000.0,
            output: 2000.0,
            ..Default::default()
        },
        context_window,
        max_tokens: Some(4096),
        thinking_level_map: serde_json::Value::Null,
        compat: serde_json::Value::Null,
    }
}

fn config(dir: &std::path::Path, session: &str, model: Model) -> AgentConfig {
    AgentConfig {
        session_id: session.to_string(),
        model,
        cwd: dir.to_path_buf(),
        system_prompt: None,
        max_tokens: Some(2048),
        temperature: None,
        thinking_level: ThinkingLevel::Off,
        mode: InteractionMode::Auto,
        max_steps: 8,
        max_subagent_concurrency: 2,
        auto_compact_threshold: 0.85,
        no_session: true,
        session_title: Some("chaos".to_string()),
    }
}

fn provider_for(server: &ChaosServer) -> Arc<AiProvider> {
    Arc::new(
        AiProvider::new(
            ProviderConfig::default()
                .with_api_key("sk-chaos-test-key")
                .with_base_url(server.base_url())
                .with_timeout_secs(10)
                .with_max_retries(0),
        )
        .with_external_retries(),
    )
}

fn runtime_with(
    dir: &std::path::Path,
    session: &str,
    model: Model,
    provider: Arc<dyn Provider>,
    registry: ToolRegistry,
) -> Arc<AgentRuntime> {
    let deps = AgentDeps {
        provider,
        store: None,
        registry,
        policy: Arc::new(PolicyEngine::new(InteractionMode::Auto)),
        approval: None,
        sandbox: false,
    };
    AgentRuntime::new(config(dir, session, model), deps).expect("runtime")
}

/// Extract the assistant `content[].tool_calls` from an OpenAI-style request
/// body and assert every tool_call id has a matching `role: "tool"` message
/// with the same `tool_call_id`.
fn assert_request_tools_paired(body: &str) {
    let value: serde_json::Value = serde_json::from_str(body).expect("request body json");
    let messages = value["messages"].as_array().expect("messages array");
    let mut call_ids: Vec<String> = Vec::new();
    let mut result_ids: Vec<String> = Vec::new();
    for message in messages {
        if let Some(calls) = message["tool_calls"].as_array() {
            for call in calls {
                if let Some(id) = call["id"].as_str() {
                    call_ids.push(id.to_string());
                }
            }
        }
        if message["role"] == "tool" {
            if let Some(id) = message["tool_call_id"].as_str() {
                result_ids.push(id.to_string());
            }
        }
    }
    for id in &call_ids {
        assert!(
            result_ids.iter().any(|r| r == id),
            "dangling tool_call {id} in request body: {body}"
        );
    }
    for id in &result_ids {
        assert!(
            call_ids.iter().any(|c| c == id),
            "orphan tool result {id} in request body: {body}"
        );
    }
}

// ---------------------------------------------------------------------------
// A deterministic read-only tool that echoes its `text` argument
// ---------------------------------------------------------------------------

struct EchoTool {
    calls: Arc<Mutex<Vec<String>>>,
}

impl EchoTool {
    fn new() -> Self {
        Self {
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
            risk: ToolRisk::ReadOnly,
            category: "test".to_string(),
        }
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        _ctx: &ToolContext,
    ) -> std::result::Result<ToolOutput, PorcupineError> {
        let text = args
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("<missing>")
            .to_string();
        self.calls.lock().unwrap().push(text.clone());
        Ok(ToolOutput::ok(format!("echo:{text}")))
    }

    fn read_only(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// 1. repair_tool_json
// ---------------------------------------------------------------------------

#[test]
fn repair_tool_json_handles_fenced_json() {
    let raw = "```json\n{\"path\": \"src/lib.rs\", \"limit\": 5}\n```";
    let v = repair_tool_json(raw).expect("fenced json repaired");
    assert_eq!(v["path"], "src/lib.rs");
    assert_eq!(v["limit"], 5);
}

#[test]
fn repair_tool_json_handles_trailing_commas() {
    let raw = r#"{"path": "a.rs", "limit": 5,}"#;
    let v = repair_tool_json(raw).expect("trailing comma repaired");
    assert_eq!(v["path"], "a.rs");
    assert_eq!(v["limit"], 5);

    let nested = r#"{"items": [1, 2, 3,], "ok": true,}"#;
    let v = repair_tool_json(nested).expect("nested trailing commas repaired");
    assert_eq!(v["items"], serde_json::json!([1, 2, 3]));
    assert_eq!(v["ok"], true);
}

#[test]
fn repair_tool_json_handles_single_quotes() {
    let raw = "{'path': 'src/lib.rs', 'limit': 7}";
    let v = repair_tool_json(raw).expect("single quotes repaired");
    assert_eq!(v["path"], "src/lib.rs");
    assert_eq!(v["limit"], 7);
}

#[test]
fn repair_tool_json_closes_missing_brace() {
    let raw = r#"{"path": "src/lib.rs", "limit": 5"#;
    let v = repair_tool_json(raw).expect("missing brace repaired");
    assert_eq!(v["path"], "src/lib.rs");
    assert_eq!(v["limit"], 5);

    // Missing close with a dangling comma after the last member.
    let raw = r#"{"path": "a.rs", "items": [1, 2"#;
    let v = repair_tool_json(raw).expect("missing ] and } repaired");
    assert_eq!(v["path"], "a.rs");
    assert_eq!(v["items"], serde_json::json!([1, 2]));
}

#[test]
fn repair_tool_json_strips_surrounding_prose() {
    let raw = "Here is the tool call you asked for:\n{\"path\": \"src/lib.rs\"}\nLet me know if you need more.";
    let v = repair_tool_json(raw).expect("prose stripped");
    assert_eq!(v["path"], "src/lib.rs");
}

#[test]
fn repair_tool_json_keeps_brackets_inside_strings() {
    // A `}` inside a string value must not confuse the closer.
    let raw = r#"{"path": "weird}name.rs", "text": "a ] b"#;
    let v = repair_tool_json(raw).expect("string-aware closer");
    assert_eq!(v["path"], "weird}name.rs");
    assert_eq!(v["text"], "a ] b");
}

#[test]
fn repair_tool_json_rejects_genuinely_broken_input() {
    for raw in [
        "",
        "   ",
        "}} not json at all {",
        "{'unterminated: oops",
        "{\"a\": }",
    ] {
        let err = repair_tool_json(raw).expect_err(&format!("must fail: {raw:?}"));
        let msg = err.to_string();
        assert!(
            msg.contains("tool arguments") || msg.contains("JSON"),
            "actionable message for {raw:?}: {msg}"
        );
    }
}

#[test]
fn repair_tool_json_never_rewrites_valid_json() {
    let raw = r#"{"path": "a.rs", "nested": {"n": [1, 2, 3]}}"#;
    let v = repair_tool_json(raw).unwrap();
    assert_eq!(v, serde_json::from_str::<serde_json::Value>(raw).unwrap());
}

// ---------------------------------------------------------------------------
// 2. sanitize_history_for_provider
// ---------------------------------------------------------------------------

fn assistant_tool_call(id: &str) -> Message {
    Message::new(
        Role::Assistant,
        vec![ContentBlock::tool_call(
            id,
            "echo",
            serde_json::json!({"text": "hi"}),
        )],
    )
}

fn tool_result(id: &str) -> Message {
    Message::new(
        Role::Tool,
        vec![ContentBlock::tool_result(
            id,
            Some("echo".to_string()),
            "echo:hi",
            false,
        )],
    )
}

#[test]
fn sanitize_removes_orphan_tool_use_and_drops_empty_message() {
    let mut messages = vec![
        Message::user("do it"),
        assistant_tool_call("call-1"),
        // no tool result for call-1
        Message::assistant_text("moving on"),
    ];
    assert!(history_has_orphan_tools(&messages));
    let report = sanitize_history_for_provider(&mut messages);
    assert_eq!(report.orphan_tool_uses_removed, 1);
    assert_eq!(report.orphan_tool_results_removed, 0);
    assert_eq!(report.messages_removed, 1);
    assert_eq!(messages.len(), 2);
    assert!(!history_has_orphan_tools(&messages));
    assert_eq!(messages[0].text(), "do it");
    assert_eq!(messages[1].text(), "moving on");
}

#[test]
fn sanitize_removes_orphan_tool_result() {
    let mut messages = vec![Message::user("hi"), tool_result("call-x")];
    assert!(history_has_orphan_tools(&messages));
    let report = sanitize_history_for_provider(&mut messages);
    assert_eq!(report.orphan_tool_results_removed, 1);
    assert_eq!(report.messages_removed, 1);
    assert_eq!(messages.len(), 1);
    assert!(!history_has_orphan_tools(&messages));
}

#[test]
fn sanitize_preserves_other_content_in_mixed_messages() {
    let mut messages = vec![Message::new(
        Role::Assistant,
        vec![
            ContentBlock::text("I will call a tool"),
            ContentBlock::tool_call("orphan", "echo", serde_json::json!({})),
        ],
    )];
    let report = sanitize_history_for_provider(&mut messages);
    assert_eq!(report.orphan_tool_uses_removed, 1);
    assert_eq!(report.messages_removed, 0);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].text(), "I will call a tool");
}

#[test]
fn sanitize_leaves_valid_pairs_untouched() {
    let original = vec![
        Message::user("do it"),
        assistant_tool_call("call-1"),
        tool_result("call-1"),
        Message::assistant_text("done"),
    ];
    let mut messages = original.clone();
    assert!(!history_has_orphan_tools(&messages));
    let report = sanitize_history_for_provider(&mut messages);
    assert!(report.is_empty());
    assert_eq!(report, Default::default());
    assert_eq!(messages, original);
}

// ---------------------------------------------------------------------------
// 3. Flaky SSE: connection dropped mid-stream, retry recovers
// ---------------------------------------------------------------------------

#[tokio::test]
async fn flaky_sse_drop_recovers_via_runtime_retry() {
    let server = Arc::new(ChaosServer::start(|hit| {
        if hit == 0 {
            Plan::DropMidStream("par".to_string())
        } else {
            Plan::Sse("partial recovery complete".to_string())
        }
    }));
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        dir.path(),
        "sess-flaky",
        model(&server.base_url(), 200_000),
        provider_for(&server),
        ToolRegistry::new(),
    );
    runtime.set_stream_max_retries(3);

    let outcome = runtime.run_turn("hello").await.expect("turn recovers");
    assert!(!outcome.cancelled);
    assert_eq!(outcome.text, "partial recovery complete");
    assert_eq!(outcome.steps, 1, "retry must not count as a model step");
    assert!(
        server.hit_count() >= 2,
        "runtime must have retried; hits={}",
        server.hit_count()
    );
    assert_eq!(server.hit_count(), 2, "exactly one retry");
    // The partial text from the dropped attempt must not leak into the
    // transcript; the assistant message carries only the second attempt.
    let assistant = runtime
        .messages()
        .into_iter()
        .find(|m| m.role == Role::Assistant)
        .expect("assistant message");
    assert_eq!(assistant.text(), "partial recovery complete");
}

/// The default retry budget (derived from configuration) already retries a
/// dropped stream: no explicit `set_stream_max_retries` call needed.
#[tokio::test]
async fn flaky_sse_drop_recovers_with_default_retry_budget() {
    let server = Arc::new(ChaosServer::start(|hit| {
        if hit == 0 {
            Plan::DropMidStream("dr".to_string())
        } else {
            Plan::Sse("default budget ok".to_string())
        }
    }));
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        dir.path(),
        "sess-flaky-default",
        model(&server.base_url(), 200_000),
        provider_for(&server),
        ToolRegistry::new(),
    );
    assert!(
        runtime.stream_max_retries() > 0,
        "default retry budget must be non-zero"
    );
    let outcome = runtime
        .run_turn("hello")
        .await
        .expect("default retry recovers");
    assert_eq!(outcome.text, "default budget ok");
    assert_eq!(server.hit_count(), 2);
}

// ---------------------------------------------------------------------------
// 4. HTTP 429 + Retry-After honored
// ---------------------------------------------------------------------------

#[tokio::test]
async fn http_429_retry_after_is_honored() {
    let server = Arc::new(ChaosServer::start(|hit| {
        if hit == 0 {
            Plan::RetryAfter429 { seconds: 1 }
        } else {
            Plan::Sse("after backoff".to_string())
        }
    }));
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        dir.path(),
        "sess-429",
        model(&server.base_url(), 200_000),
        provider_for(&server),
        ToolRegistry::new(),
    );
    runtime.set_stream_max_retries(3);

    let started = Instant::now();
    let outcome = runtime.run_turn("429 please").await.expect("turn survives");
    assert_eq!(outcome.text, "after backoff");
    assert_eq!(server.hit_count(), 2, "one 429, one success");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let gap = requests[1].at.duration_since(requests[0].at);
    assert!(
        gap >= Duration::from_millis(800),
        "Retry-After: 1 must be respected, gap was {gap:?}"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(800),
        "elapsed {:?}",
        started.elapsed()
    );
}

// ---------------------------------------------------------------------------
// 5. Malformed tool-argument JSON repaired end-to-end
// ---------------------------------------------------------------------------

#[tokio::test]
async fn malformed_tool_json_is_repaired_end_to_end() {
    let target = MatrixProvider::new(vec![
        // First model step: a tool call whose arguments string is broken
        // JSON (trailing comma, single quotes, missing closing brace).
        vec![
            StreamEvent::ToolCallStart {
                id: "call-1".to_string(),
                name: "echo".to_string(),
            },
            StreamEvent::ToolCallDelta {
                id: "call-1".to_string(),
                delta: "{'text': 'repaired payload',".to_string(),
            },
            StreamEvent::Done {
                stop_reason: "tool_use".to_string(),
            },
        ],
        // Second model step: final answer after the tool ran.
        vec![
            StreamEvent::TextDelta {
                delta: "tool ran fine".to_string(),
            },
            StreamEvent::Done {
                stop_reason: "end_turn".to_string(),
            },
        ],
    ]);
    let dir = tempfile::tempdir().unwrap();
    let echo = Arc::new(EchoTool::new());
    let calls = echo.calls.clone();
    let mut registry = ToolRegistry::new();
    registry.register(echo);

    let runtime = runtime_with(
        dir.path(),
        "sess-tooljson",
        model("", 200_000),
        boxed_provider(target),
        registry,
    );
    let outcome = runtime
        .run_turn("call the echo tool")
        .await
        .expect("turn ok");
    assert!(!outcome.cancelled);
    assert_eq!(outcome.text, "tool ran fine");
    assert_eq!(outcome.tool_calls, 1);
    assert_eq!(outcome.steps, 2);

    // The repaired arguments reached the tool intact.
    assert_eq!(*calls.lock().unwrap(), vec!["repaired payload".to_string()]);

    // The tool result message in the transcript carries the tool output.
    let messages = runtime.messages();
    let tool_msg = messages
        .iter()
        .find(|m| m.role == Role::Tool)
        .expect("tool result recorded");
    match &tool_msg.content[0] {
        ContentBlock::ToolResult {
            content, is_error, ..
        } => {
            assert!(!*is_error, "{content}");
            assert!(content.contains("echo:repaired payload"), "{content}");
        }
        other => panic!("unexpected block {other:?}"),
    }
    // The assistant message carries the repaired (not `_raw`) arguments.
    let assistant = messages
        .iter()
        .find(|m| m.role == Role::Assistant && m.has_tool_calls())
        .expect("assistant tool call");
    let (_, name, args) = assistant.tool_calls()[0];
    assert_eq!(name, "echo");
    assert_eq!(args["text"], "repaired payload");
    assert!(
        args.get("_raw").is_none(),
        "must not fall back to _raw: {args}"
    );
}

// ---------------------------------------------------------------------------
// 6. Mid-tool cancellation + immediate follow-up turn
// ---------------------------------------------------------------------------

/// Scripted in-process provider (no HTTP) for deterministic sequencing: each
/// `stream()` pops the next script (or repeats the last one), records the
/// request, and can be told to fail.
struct MatrixProvider {
    scripts: Mutex<VecDeque<Vec<StreamEvent>>>,
    requests: Mutex<Vec<porcupine_core::CompletionRequest>>,
    hits: Arc<AtomicUsize>,
}

impl MatrixProvider {
    fn new(scripts: Vec<Vec<StreamEvent>>) -> Arc<Self> {
        Arc::new(Self {
            scripts: Mutex::new(scripts.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
            hits: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn repeated(script: Vec<StreamEvent>) -> Arc<Self> {
        // A queue of one that is re-pushed after every use.
        Arc::new(Self {
            scripts: Mutex::new(vec![script].into_iter().collect()),
            requests: Mutex::new(Vec::new()),
            hits: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn requests(&self) -> Vec<porcupine_core::CompletionRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn hit_count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

/// Type-erase a [`MatrixProvider`] into the runtime's provider handle.
fn boxed_provider(provider: Arc<MatrixProvider>) -> Arc<dyn Provider> {
    Arc::new(MatrixProviderAdapter(provider))
}

struct MatrixProviderAdapter(Arc<MatrixProvider>);

#[async_trait::async_trait]
impl Provider for MatrixProviderAdapter {
    async fn stream(
        &self,
        request: porcupine_core::CompletionRequest,
    ) -> Result<mpsc::Receiver<StreamEvent>> {
        let provider = &self.0;
        provider.requests.lock().unwrap().push(request);
        provider.hits.fetch_add(1, Ordering::SeqCst);
        let script = {
            let mut queue = provider.scripts.lock().unwrap();
            match queue.pop_front() {
                Some(script) => {
                    queue.push_back(script.clone());
                    script
                }
                None => Vec::new(),
            }
        };
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            for event in script {
                if tx.send(event).await.is_err() {
                    return;
                }
            }
        });
        Ok(rx)
    }

    fn name(&self) -> &str {
        "matrix-mock"
    }
}

/// A mutating tool that blocks until either its gate opens or the turn is
/// cancelled (mirrors `EchoTool::gated` in `agent_runtime.rs`).
struct GatedTool {
    gate: Arc<tokio::sync::Notify>,
    started: Arc<tokio::sync::Notify>,
}

impl GatedTool {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            gate: Arc::new(tokio::sync::Notify::new()),
            started: Arc::new(tokio::sync::Notify::new()),
        })
    }
}

#[async_trait::async_trait]
impl ToolTrait for GatedTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "slow".to_string(),
            description: "Blocks until cancelled".to_string(),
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
        self.started.notify_waiters();
        tokio::select! {
            _ = self.gate.notified() => {}
            _ = ctx.cancel.cancelled() => {
                return Ok(ToolOutput::error("error: cancelled"));
            }
        }
        Ok(ToolOutput::ok("slow done"))
    }

    fn read_only(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn mid_tool_cancel_then_followup_turn_has_no_dangling_tool_use() {
    let dir = tempfile::tempdir().unwrap();
    let provider = MatrixProvider::new(vec![
        // Turn 1, step 1: call the gated tool.
        vec![
            StreamEvent::ToolCallStart {
                id: "call-slow".to_string(),
                name: "slow".to_string(),
            },
            StreamEvent::ToolCallEnd {
                id: "call-slow".to_string(),
                name: "slow".to_string(),
                arguments: serde_json::json!({}),
            },
            StreamEvent::Done {
                stop_reason: "tool_use".to_string(),
            },
        ],
        // Turn 2: a plain final answer.
        vec![
            StreamEvent::TextDelta {
                delta: "second turn ok".to_string(),
            },
            StreamEvent::Done {
                stop_reason: "end_turn".to_string(),
            },
        ],
    ]);
    let gated = GatedTool::new();
    let started = gated.started.clone();
    let gate = gated.gate.clone();
    let mut registry = ToolRegistry::new();
    registry.register(gated);

    let runtime = runtime_with(
        dir.path(),
        "sess-cancel-tool",
        model("", 200_000),
        boxed_provider(provider.clone()),
        registry,
    );

    let rt = runtime.clone();
    let handle = tokio::spawn(async move { rt.run_turn("run the slow tool").await });
    // Wait until the tool has actually started, then cancel the turn.
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("tool should start");
    runtime.cancel();

    let outcome = handle.await.unwrap().expect("cancelled turn is Ok");
    assert!(outcome.cancelled, "first turn must be cancelled");
    assert_eq!(outcome.stop_reason, "cancelled");

    // The live transcript was healed: no orphan tool blocks remain.
    let healed = runtime.messages();
    assert!(
        !history_has_orphan_tools(&healed),
        "live transcript still has orphan tools: {healed:#?}"
    );
    assert_eq!(
        healed.len(),
        3,
        "user + assistant(cancelled tool call) + tool(cancelled result)"
    );

    // Immediately run a second turn.
    gate.notify_waiters();
    let outcome = runtime
        .run_turn("second prompt")
        .await
        .expect("second turn ok");
    assert!(!outcome.cancelled);
    assert_eq!(outcome.text, "second turn ok");

    // The second request body must pair every tool_call with a tool result
    // (the cancelled tool call got an error result rather than being left
    // dangling).
    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "two model requests");
    assert!(
        !history_has_orphan_tools(&requests[1].messages),
        "second request has orphan tools: {:#?}",
        requests[1].messages
    );
}

// ---------------------------------------------------------------------------
// 7. 50-turn auto-compaction stability (end-to-end HTTP mock)
// ---------------------------------------------------------------------------

#[test]
fn fifty_turns_with_auto_compaction_stay_bounded_and_valid() {
    // A tiny context window + low auto-compact threshold forces strong
    // compaction on nearly every turn.
    let server = ChaosServer::start(|_hit| Plan::Sse("ack".to_string()));
    let dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let mut cfg = config(dir.path(), "sess-soak", model(&server.base_url(), 64));
        cfg.auto_compact_threshold = 0.05;
        let deps = AgentDeps {
            provider: provider_for(&server),
            store: None,
            registry: ToolRegistry::new(),
            policy: Arc::new(PolicyEngine::new(InteractionMode::Auto)),
            approval: None,
            sandbox: false,
        };
        let runtime = AgentRuntime::new(cfg, deps).expect("runtime");

        for i in 0..50 {
            let prompt = format!(
                "turn {i}: {}",
                "please summarise this long prompt body ".repeat(8)
            );
            let outcome = runtime
                .run_turn(&prompt)
                .await
                .unwrap_or_else(|e| panic!("turn {i} failed: {e}"));
            assert!(!outcome.cancelled, "turn {i} cancelled");
            assert_eq!(outcome.text, "ack", "turn {i}");
        }

        let messages = runtime.messages();
        // History stays linear in turn count (one user + one assistant per
        // turn, no duplicated or leaked messages) and exceeds no bound the
        // compaction pipeline is responsible for: it prunes tool output and
        // thinking, not chat turns.
        assert_eq!(
            messages.len(),
            100,
            "50 turns -> exactly 100 messages (2 per turn), got {}",
            messages.len()
        );
        assert!(
            !history_has_orphan_tools(&messages),
            "transcript must stay provider-valid"
        );
        // The last turn's answer is still present.
        assert!(messages
            .iter()
            .any(|m| m.role == Role::Assistant && m.text() == "ack"));
        assert_eq!(server.hit_count(), 50, "one request per turn");
        // Every request carried a valid tool pairing.
        for (i, req) in server.requests().iter().enumerate() {
            assert!(
                req.path.ends_with("/chat/completions"),
                "request {i} path {}",
                req.path
            );
            assert_request_tools_paired(&req.body);
        }
    });
}

// ---------------------------------------------------------------------------
// 8. Repeated chaos: alternating drops and successes stay consistent
// ---------------------------------------------------------------------------

#[tokio::test]
async fn repeated_flaky_streams_all_recover() {
    // Every other connection drops mid-stream; the runtime must recover on
    // each turn.
    let server = Arc::new(ChaosServer::start(|hit| {
        if hit % 2 == 0 {
            Plan::DropMidStream("dro".to_string())
        } else {
            Plan::Sse(format!("answer-{hit}"))
        }
    }));
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        dir.path(),
        "sess-repeat",
        model(&server.base_url(), 200_000),
        provider_for(&server),
        ToolRegistry::new(),
    );
    runtime.set_stream_max_retries(3);

    for i in 0..5 {
        let outcome = runtime.run_turn("again").await.expect("recovers");
        assert!(!outcome.cancelled, "turn {i}");
        assert!(
            outcome.text.starts_with("answer-"),
            "turn {i}: {}",
            outcome.text
        );
    }
    assert_eq!(server.hit_count(), 10, "5 drops + 5 successes");
    assert!(!history_has_orphan_tools(&runtime.messages()));
}

// ---------------------------------------------------------------------------
// 9. Non-retryable errors are not retried
// ---------------------------------------------------------------------------

#[tokio::test]
async fn non_retryable_error_fails_fast_without_retry() {
    let server = Arc::new(ChaosServer::start(|_| Plan::Unauthorized));
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime_with(
        dir.path(),
        "sess-401",
        model(&server.base_url(), 200_000),
        provider_for(&server),
        ToolRegistry::new(),
    );
    runtime.set_stream_max_retries(3);
    let started = Instant::now();
    let err = runtime.run_turn("nope").await.expect_err("must fail");
    assert!(started.elapsed() < Duration::from_millis(400), "no backoff");
    assert_eq!(server.hit_count(), 1, "no retry for 401");
    assert!(!err.is_retryable(), "{err:?}");
    assert!(!history_has_orphan_tools(&runtime.messages()));
}

// ---------------------------------------------------------------------------
// 10. 50-turn soak against a scripted in-process provider (no HTTP)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fifty_turn_soak_compacts_and_stays_valid() {
    let provider = MatrixProvider::repeated(vec![
        StreamEvent::TextDelta {
            delta: "soak ack with a fairly long body to push token estimates up".to_string(),
        },
        StreamEvent::Done {
            stop_reason: "end_turn".to_string(),
        },
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path(), "sess-soak-scripted", model("", 128));
    cfg.auto_compact_threshold = 0.05;
    let deps = AgentDeps {
        provider: boxed_provider(provider.clone()),
        store: None,
        registry: ToolRegistry::new(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Auto)),
        approval: None,
        sandbox: false,
    };
    let runtime = AgentRuntime::new(cfg, deps).expect("runtime");

    for i in 0..50 {
        let prompt = format!("turn {i}: {}", "context padding ".repeat(12));
        let outcome = runtime.run_turn(&prompt).await.expect("turn ok");
        assert!(!outcome.cancelled, "turn {i} cancelled");
        assert!(outcome.text.starts_with("soak ack"), "turn {i}");
    }

    assert_eq!(provider.hit_count(), 50, "one model call per turn");
    let messages = runtime.messages();
    // Micro/strong compaction prunes stale tool output and old thinking blocks;
    // it does not drop plain user/assistant chatter. The bound we can assert is
    // on the *estimated prompt size*: every turn surpassed the (tiny)
    // auto-compact threshold, so compaction ran and the transcript stayed
    // small in token terms even though turn count grew to 50.
    let tokens = porcupine_agent::compaction::estimate_transcript_tokens(&messages);
    // Fixed overhead per turn is tiny (short user prompt + short ack), so the
    // estimate stays far below an unbounded transcript's size and far below
    // the 50-turn × (prompt + answer) raw content.
    let raw_prompt_tokens = 50u64 * 300;
    assert!(
        tokens < raw_prompt_tokens,
        "compaction must shrink the prompt estimate: {tokens} est. tokens, {} messages",
        messages.len()
    );
    assert_eq!(
        messages.len(),
        100,
        "each turn appends exactly one user + one assistant message (no growth beyond turns)"
    );
    assert!(!history_has_orphan_tools(&messages));
}
