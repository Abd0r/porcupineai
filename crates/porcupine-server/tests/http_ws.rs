use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::post;
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use porcupine_agent::{AgentConfig, AgentDeps, AgentRuntime};
use porcupine_core::{
    CompletionRequest, InteractionMode, Model, ModelCost, PorcupineError, Provider, Result,
    StreamEvent, ThinkingLevel, WireApi,
};
use porcupine_sandbox::PolicyEngine;
use porcupine_server::mcp::McpClient;
use porcupine_server::mcp::McpTransportConfig;
use porcupine_server::{serve_http, ServerConfig};
use porcupine_storage::SessionStore;
use porcupine_tools::ToolRegistry;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

struct MockProvider {
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl Provider for MockProvider {
    async fn stream(&self, request: CompletionRequest) -> Result<mpsc::Receiver<StreamEvent>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let echo = request
            .messages
            .iter()
            .rev()
            .find(|m| m.role == porcupine_core::Role::User)
            .map(|m| m.text())
            .unwrap_or_default();
        let (tx, rx) = mpsc::channel(32);
        tokio::spawn(async move {
            let _ = tx
                .send(StreamEvent::TextDelta {
                    delta: format!("echo({n}): {echo}"),
                })
                .await;
            let _ = tx
                .send(StreamEvent::Usage {
                    input_tokens: 12,
                    output_tokens: 4,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                })
                .await;
            let _ = tx
                .send(StreamEvent::Done {
                    stop_reason: "stop".to_string(),
                })
                .await;
        });
        Ok(rx)
    }

    fn name(&self) -> &str {
        "mock"
    }
}

fn mock_model() -> Model {
    Model {
        id: "mock-1".to_string(),
        name: "Mock 1".to_string(),
        provider: "mock".into(),
        api: WireApi::OpenAiCompletions,
        base_url: "http://127.0.0.1:1".to_string(),
        reasoning: false,
        input: vec!["text".to_string()],
        cost: ModelCost::default(),
        context_window: 128_000,
        max_tokens: Some(1024),
        thinking_level_map: Value::Null,
        compat: Value::Null,
    }
}

async fn build_runtime(dir: &std::path::Path) -> Arc<AgentRuntime> {
    let store = Arc::new(SessionStore::open(&dir.join("sessions.db")).unwrap());
    let cfg = AgentConfig {
        session_id: "test-session".to_string(),
        model: mock_model(),
        cwd: dir.to_path_buf(),
        system_prompt: None,
        max_tokens: None,
        temperature: None,
        thinking_level: ThinkingLevel::Off,
        mode: InteractionMode::Normal,
        max_steps: 8,
        max_subagent_concurrency: 2,
        auto_compact_threshold: 0.85,
        no_session: false,
        session_title: Some("test".to_string()),
    };
    let deps = AgentDeps {
        provider: Arc::new(MockProvider {
            calls: AtomicUsize::new(0),
        }),
        store: Some(store),
        registry: ToolRegistry::core(),
        policy: Arc::new(PolicyEngine::new(InteractionMode::Normal)),
        approval: None,
        sandbox: false,
    };
    AgentRuntime::new(cfg, deps).unwrap()
}

#[tokio::test]
async fn health_and_wait_prompt() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = build_runtime(tmp.path()).await;
    let store = Arc::new(SessionStore::open(&tmp.path().join("sessions.db")).unwrap());
    let handle = serve_http(
        ServerConfig {
            bind: "127.0.0.1".to_string(),
            port: 0,
            web_dir: None,
            cors_any: true,
            api_token: None,
        },
        runtime,
        Some(store),
    )
    .await
    .unwrap();

    let base = handle.url();
    let health: Value = reqwest::get(format!("{base}/api/health"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["name"], "porcupine-rs");
    assert_eq!(health["session_id"], "test-session");

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/api/prompt"))
        .json(&json!({"prompt": "hello", "wait": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["outcome"]["text"], "echo(0): hello");

    let session: Value = client
        .get(format!("{base}/api/session"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(session["message_count"].as_u64().unwrap() >= 2);

    let sessions: Value = client
        .get(format!("{base}/api/sessions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);

    let missing = client
        .get(format!("{base}/api/sessions/does-not-exist"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);

    handle.stop().await;
}

#[tokio::test]
async fn ws_snapshot_and_prompt_events() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = build_runtime(tmp.path()).await;
    let handle = serve_http(
        ServerConfig {
            bind: "127.0.0.1".to_string(),
            port: 0,
            web_dir: None,
            cors_any: true,
            api_token: None,
        },
        runtime,
        None,
    )
    .await
    .unwrap();

    let (mut ws, _resp) = tokio_tungstenite::connect_async(handle.ws_url())
        .await
        .expect("ws connect");
    let first = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let first_text = match first {
        tokio_tungstenite::tungstenite::Message::Text(t) => t.to_string(),
        other => panic!("expected text snapshot, got {other:?}"),
    };
    let snap: Value = serde_json::from_str(&first_text).unwrap();
    assert_eq!(snap["type"], "snapshot");
    assert_eq!(snap["session_id"], "test-session");

    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        json!({"type": "prompt", "text": "via ws"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    let mut saw_turn_finished = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        let msg = tokio::time::timeout(Duration::from_secs(3), ws.next()).await;
        let Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t)))) = msg else {
            continue;
        };
        let v: Value = serde_json::from_str(t.as_str()).unwrap();
        if v["type"] == "turn_finished" {
            assert_eq!(v["text"], "echo(0): via ws");
            saw_turn_finished = true;
            break;
        }
    }
    assert!(saw_turn_finished, "did not receive turn_finished event");
    handle.stop().await;
}

#[tokio::test]
async fn mcp_stdio_lists_and_calls_tools() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mock_mcp.py");
    let mut client = McpClient::connect(McpTransportConfig::Stdio {
        command: "python3".to_string(),
        args: vec!["-u".to_string(), script.to_string()],
        env: Vec::new(),
    })
    .await
    .expect("connect stdio mcp");
    assert_eq!(client.server_info()["name"], "mock-mcp");
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");
    let text = client
        .call_tool_text("echo", json!({"text": "hi"}))
        .await
        .unwrap();
    assert_eq!(text, "echo: hi");
    client.close().await.unwrap();
}

#[derive(Clone)]
struct MockMcpState;

async fn mcp_json_handler(State(_): State<MockMcpState>, Json(req): Json<Value>) -> Json<Value> {
    let id = req.get("id").cloned().unwrap_or(json!(1));
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let result = match method {
        "initialize" => {
            json!({"protocolVersion": "2025-03-26", "capabilities": {"tools": {}}, "serverInfo": {"name": "mock-http", "version": "0"}})
        }
        "tools/list" => {
            json!({"tools": [{"name": "add", "description": "add numbers", "inputSchema": {"type": "object"}}]})
        }
        "tools/call" => {
            let args = req
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or(json!({}));
            let sum = args["a"].as_i64().unwrap_or(0) + args["b"].as_i64().unwrap_or(0);
            json!({"content": [{"type": "text", "text": sum.to_string()}], "isError": false})
        }
        _ => json!({}),
    };
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

async fn mcp_sse_handler(
    State(_): State<MockMcpState>,
    Json(req): Json<Value>,
) -> Sse<impl futures_util::Stream<Item = std::result::Result<Event, Infallible>>> {
    let id = req.get("id").cloned().unwrap_or(json!(1));
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let result = match method {
        "initialize" => {
            json!({"protocolVersion": "2025-03-26", "capabilities": {}, "serverInfo": {"name": "mock-sse", "version": "0"}})
        }
        "tools/list" => {
            json!({"tools": [{"name": "ping", "description": "ping", "inputSchema": {"type": "object"}}]})
        }
        _ => json!({}),
    };
    let payload = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
    let stream =
        futures_util::stream::once(
            async move { Ok(Event::default().event("message").data(payload)) },
        );
    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[tokio::test]
async fn mcp_http_json_and_sse() {
    let app_json = Router::new()
        .route("/mcp", post(mcp_json_handler))
        .with_state(MockMcpState);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app_json).await;
    });

    let mut client = McpClient::connect(McpTransportConfig::Http {
        url: format!("http://{addr}/mcp"),
        headers: Vec::new(),
    })
    .await
    .unwrap();
    assert_eq!(client.server_info()["name"], "mock-http");
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools[0].name, "add");
    assert_eq!(
        client
            .call_tool_text("add", json!({"a": 2, "b": 3}))
            .await
            .unwrap(),
        "5"
    );
    server.abort();

    let app_sse = Router::new()
        .route("/sse", post(mcp_sse_handler))
        .with_state(MockMcpState);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app_sse).await;
    });
    let mut client = McpClient::connect(McpTransportConfig::Http {
        url: format!("http://{addr}/sse"),
        headers: Vec::new(),
    })
    .await
    .unwrap();
    assert_eq!(client.server_info()["name"], "mock-sse");
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools[0].name, "ping");
    server.abort();
}

#[test]
fn mcp_rejects_bad_transport_constructions_cleanly() {
    // A non-existent stdio command must surface a protocol error, not panic.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let err = rt.block_on(McpClient::connect(McpTransportConfig::Stdio {
        command: "/definitely/not/a/real/binary-porcupine".to_string(),
        args: Vec::new(),
        env: Vec::new(),
    }));
    assert!(err.is_err());
    let msg = err.err().unwrap().to_string();
    assert!(msg.contains("mcp stdio spawn"), "unexpected error: {msg}");
    let _ = PorcupineError::Protocol(String::new());
}
