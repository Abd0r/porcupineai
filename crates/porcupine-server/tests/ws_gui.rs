//! P2B tests for the live WebSocket protocol (`/api/ws`) and the embedded
//! Ember Neon Web UI (`web_ui.rs` + `assets/index.html`).

use futures_util::{SinkExt, StreamExt};
use porcupine_agent::{AgentConfig, AgentDeps, AgentRuntime};
use porcupine_ai::ModelCatalog;
use porcupine_core::{
    CompletionRequest, InteractionMode, Model, ModelCost, Provider, Result, StreamEvent,
    ThinkingLevel, WireApi,
};
use porcupine_sandbox::PolicyEngine;
use porcupine_server::{serve_http_with, AppState, QuestionBroker, ServerConfig};
use porcupine_storage::SessionStore;
use porcupine_tools::ToolRegistry;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

// ------------------------------------------------------------------ harness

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

struct Harness {
    /// Keeps the temp home directory alive for the lifetime of the server.
    _tmp: tempfile::TempDir,
    handle: porcupine_server::ServerHandle,
    questions: Arc<QuestionBroker>,
}

impl Harness {
    fn ws_url(&self) -> String {
        format!("ws://{}/api/ws", self.handle.addr)
    }
}

/// Start a server bound to an ephemeral port with the given web directory and
/// a caller-supplied `AppState`.
async fn start(web_dir: Option<std::path::PathBuf>) -> Harness {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = build_runtime(tmp.path()).await;
    let store = Arc::new(SessionStore::open(&tmp.path().join("sessions.db")).unwrap());
    let questions = Arc::new(QuestionBroker::new());
    let state = AppState::new(runtime, Some(store))
        .with_catalog(ModelCatalog::builtin())
        .with_questions(questions.clone());
    let handle = serve_http_with(
        ServerConfig {
            bind: "127.0.0.1".to_string(),
            port: 0,
            web_dir,
            cors_any: true,
            api_token: None,
        },
        state,
    )
    .await
    .unwrap();
    Harness {
        _tmp: tmp,
        handle,
        questions,
    }
}

async fn recv_frame(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Value {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for a ws frame")
            .expect("ws stream ended")
            .expect("ws error");
        if let tokio_tungstenite::tungstenite::Message::Text(text) = msg {
            return serde_json::from_str(text.as_str()).expect("frame is json");
        }
    }
}

async fn send_frame(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    value: Value,
) {
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        value.to_string().into(),
    ))
    .await
    .unwrap();
}

/// Wait for the first frame whose `type` matches `wanted`.
async fn wait_for_type(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    wanted: &str,
) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let frame = tokio::time::timeout_at(deadline, recv_frame(ws))
            .await
            .unwrap_or_else(|_| panic!("no `{wanted}` frame arrived"));
        if frame["type"] == wanted {
            return frame;
        }
    }
}

// ------------------------------------------------------------------ headless 404

#[tokio::test]
async fn unknown_route_returns_json_404() {
    let h = start(None).await;
    let base = h.handle.url();
    let client = reqwest::Client::new();

    for path in ["/api/does-not-exist", "/some/route"] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status(), 404);
        assert!(resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .starts_with("application/json"));
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["code"], "not_found");
        assert_eq!(body["error"], "not found");
    }
    h.handle.stop().await;
}

// ------------------------------------------------------------------ ws protocol

#[tokio::test]
async fn ws_commands_and_acks() {
    let h = start(None).await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(h.ws_url())
        .await
        .expect("ws connect");

    // First frame is the snapshot with the frozen legacy keys.
    let snap = recv_frame(&mut ws).await;
    assert_eq!(snap["type"], "snapshot");
    assert_eq!(snap["session_id"], "test-session");
    assert!(snap.get("model").is_some());
    assert!(snap.get("plan").is_some());
    assert!(snap.get("usage").is_some());
    assert!(snap.get("cost_usd").is_some());
    assert!(snap.get("subagents").is_some());

    // ping -> pong
    send_frame(&mut ws, json!({"type": "ping"})).await;
    let pong = recv_frame(&mut ws).await;
    assert_eq!(pong["type"], "pong");

    // snapshot -> snapshot
    send_frame(&mut ws, json!({"type": "snapshot"})).await;
    let snap2 = recv_frame(&mut ws).await;
    assert_eq!(snap2["type"], "snapshot");
    assert_eq!(snap2["session_id"], "test-session");

    // unknown command -> error frame
    send_frame(&mut ws, json!({"type": "flibbertigibbet"})).await;
    let err = recv_frame(&mut ws).await;
    assert_eq!(err["type"], "error");
    assert!(err["message"].as_str().unwrap().contains("unknown command"));

    // invalid JSON -> error frame
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        "{not json".to_string().into(),
    ))
    .await
    .unwrap();
    let bad = recv_frame(&mut ws).await;
    assert_eq!(bad["type"], "error");
    assert!(bad["message"].as_str().unwrap().contains("invalid json"));

    // mode set to auto -> ack with the label
    send_frame(&mut ws, json!({"type": "mode", "value": "auto"})).await;
    let mode = recv_frame(&mut ws).await;
    assert_eq!(mode["type"], "mode");
    assert_eq!(mode["mode"], "auto");

    // mode with no value cycles (auto -> ask)
    send_frame(&mut ws, json!({"type": "mode"})).await;
    let cycled = recv_frame(&mut ws).await;
    assert_eq!(cycled["type"], "mode");
    assert_eq!(cycled["mode"], "ask");

    // an invalid mode is rejected, not applied
    send_frame(&mut ws, json!({"type": "mode", "value": "chaos"})).await;
    let bad_mode = recv_frame(&mut ws).await;
    assert_eq!(bad_mode["type"], "error");
    assert!(bad_mode["message"]
        .as_str()
        .unwrap()
        .contains("unknown mode"));

    // theme ack
    send_frame(&mut ws, json!({"type": "theme", "name": "midnight-cyan"})).await;
    let theme = recv_frame(&mut ws).await;
    assert_eq!(theme["type"], "theme");
    assert_eq!(theme["name"], "midnight-cyan");

    // an over-long theme name is rejected
    let long = "x".repeat(80);
    send_frame(&mut ws, json!({"type": "theme", "name": long})).await;
    let bad_theme = recv_frame(&mut ws).await;
    assert_eq!(bad_theme["type"], "error");

    // model: catalog lookup against the builtin catalog.
    let catalog = ModelCatalog::builtin();
    let known = catalog
        .default_model()
        .or_else(|| catalog.models().into_iter().next())
        .expect("builtin catalog has at least one model");
    send_frame(
        &mut ws,
        json!({"type": "model", "provider": known.provider.as_str(), "model": known.id}),
    )
    .await;
    let model_ack = recv_frame(&mut ws).await;
    assert_eq!(model_ack["type"], "model", "got {model_ack}");
    assert_eq!(model_ack["model"], known.full_ref());
    assert_eq!(model_ack["provider"], known.provider.as_str());

    // unknown model -> error frame
    send_frame(
        &mut ws,
        json!({"type": "model", "model": "definitely-not-a-model"}),
    )
    .await;
    let bad_model = recv_frame(&mut ws).await;
    assert_eq!(bad_model["type"], "error");
    assert!(bad_model["message"]
        .as_str()
        .unwrap()
        .contains("unknown model"));

    // abort ack
    send_frame(&mut ws, json!({"type": "abort"})).await;
    let abort = recv_frame(&mut ws).await;
    assert_eq!(abort["type"], "abort");
    assert_eq!(abort["ok"], true);

    drop(ws);
    h.handle.stop().await;
}

#[tokio::test]
async fn ws_ask_question_round_trip() {
    let h = start(None).await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(h.ws_url())
        .await
        .expect("ws connect");
    let snap = recv_frame(&mut ws).await;
    assert_eq!(snap["type"], "snapshot");

    // Ask a question from a background task; the broker broadcasts it to us.
    let broker = h.questions.clone();
    let asker = tokio::spawn(async move {
        broker
            .ask(
                "Which branch should I use?".to_string(),
                vec!["main".to_string(), "develop".to_string()],
                true,
            )
            .await
    });

    let q = wait_for_type(&mut ws, "ask_question").await;
    assert_eq!(q["question"], "Which branch should I use?");
    assert_eq!(q["options"][0], "main");
    assert_eq!(q["allow_free_text"], true);
    let id = q["id"].as_str().unwrap().to_string();

    // Answer it.
    send_frame(
        &mut ws,
        json!({"type": "ask_answer", "id": id, "answer": "develop"}),
    )
    .await;
    let ack = wait_for_type(&mut ws, "ask_answered").await;
    assert_eq!(ack["id"], id);
    assert_eq!(ack["ok"], true);

    let answer = tokio::time::timeout(Duration::from_secs(5), asker)
        .await
        .expect("ask() did not resolve")
        .unwrap();
    assert_eq!(answer.as_deref(), Some("develop"));

    // Answering an unknown id is `ok:false`, not an error frame.
    send_frame(
        &mut ws,
        json!({"type": "ask_answer", "id": "no-such-question", "answer": "x"}),
    )
    .await;
    let ack = wait_for_type(&mut ws, "ask_answered").await;
    assert_eq!(ack["ok"], false);

    // An empty answer cancels the pending question (ask() resolves to None).
    let broker = h.questions.clone();
    let asker =
        tokio::spawn(async move { broker.ask("Proceed?".to_string(), vec![], false).await });
    let q = wait_for_type(&mut ws, "ask_question").await;
    assert_eq!(q["allow_free_text"], false);
    let id = q["id"].as_str().unwrap().to_string();
    send_frame(
        &mut ws,
        json!({"type": "ask_answer", "id": id, "answer": ""}),
    )
    .await;
    let ack = wait_for_type(&mut ws, "ask_answered").await;
    assert_eq!(ack["ok"], true);
    let answer = tokio::time::timeout(Duration::from_secs(5), asker)
        .await
        .expect("ask() did not resolve on cancel")
        .unwrap();
    assert!(answer.is_none(), "empty answer must cancel the question");

    drop(ws);
    h.handle.stop().await;
}

#[tokio::test]
async fn ws_prompt_streams_turn_and_legacy_ws_alias() {
    let h = start(None).await;
    let legacy = format!("ws://{}/ws", h.handle.addr);
    let (mut ws, _resp) = tokio_tungstenite::connect_async(legacy)
        .await
        .expect("legacy ws connect");
    let snap = recv_frame(&mut ws).await;
    assert_eq!(snap["type"], "snapshot");

    send_frame(&mut ws, json!({"type": "prompt", "text": "via ws"})).await;
    let finished = wait_for_type(&mut ws, "turn_finished").await;
    assert_eq!(finished["text"], "echo(0): via ws");

    // A second client on `/api/ws` also receives a fresh snapshot.
    let (mut ws2, _resp) = tokio_tungstenite::connect_async(h.ws_url())
        .await
        .expect("api ws connect");
    let snap2 = recv_frame(&mut ws2).await;
    assert_eq!(snap2["type"], "snapshot");

    drop(ws);
    drop(ws2);
    h.handle.stop().await;
}
