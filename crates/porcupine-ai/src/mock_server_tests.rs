//! Integration tests against a local mock HTTP server built on
//! `tokio::net::TcpListener`. No external network is required.

use crate::provider::{AiProvider, ProviderConfig};
use crate::{ModelCatalog, SseDecoder};
use porcupine_core::{
    collect_stream, CompletionRequest, Message, Model, Provider, ProviderId, StreamEvent,
    ThinkingLevel, WireApi,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(|s| s.as_str())
    }

    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).expect("request body must be JSON")
    }
}

/// A planned HTTP response.
#[derive(Debug, Clone)]
struct MockResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
    /// When set, the body is written in these byte chunks with a short pause
    /// between them (simulates split network reads).
    chunk_size: Option<usize>,
}

impl MockResponse {
    fn sse(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: body.into(),
            chunk_size: None,
        }
    }

    fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.into(),
            chunk_size: None,
        }
    }

    fn chunked(mut self, size: usize) -> Self {
        self.chunk_size = Some(size);
        self
    }
}

struct MockServer {
    addr: std::net::SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    hits: Arc<AtomicUsize>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl MockServer {
    /// Spawn a server that replies with the scripted responses in order,
    /// repeating the last one once exhausted.
    async fn start(script: Vec<MockResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let script = Arc::new(script);
        let requests_task = requests.clone();
        let hits_task = hits.clone();

        tokio::spawn(async move {
            loop {
                let accept = tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => accepted,
                };
                let Ok((socket, _peer)) = accept else { break };
                let requests = requests_task.clone();
                let hits = hits_task.clone();
                let script = script.clone();
                tokio::spawn(async move {
                    let _ = handle_connection(socket, requests, hits, script).await;
                });
            }
        });

        Self {
            addr,
            requests,
            hits,
            _shutdown: shutdown_tx,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn hit_count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

async fn handle_connection(
    mut socket: tokio::net::TcpStream,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    hits: Arc<AtomicUsize>,
    script: Arc<Vec<MockResponse>>,
) -> std::io::Result<()> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    // Read until the header terminator.
    let header_end;
    loop {
        let n = socket.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            header_end = pos;
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_string();
            if name == "content-length" {
                content_length = value.parse().unwrap_or(0);
            }
            headers.insert(name, value);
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
    requests.lock().unwrap().push(RecordedRequest {
        method,
        path,
        headers,
        body,
    });

    let index = hits.fetch_add(1, Ordering::SeqCst);
    let response = script
        .get(index.min(script.len().saturating_sub(1)))
        .cloned()
        .unwrap_or(MockResponse::json(500, "{}"));

    let mut out = format!(
        "HTTP/1.1 {} {}\r\ncontent-length: {}\r\nconnection: close\r\n",
        response.status,
        reason_phrase(response.status),
        response.body.len()
    );
    for (name, value) in &response.headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("\r\n");
    socket.write_all(out.as_bytes()).await?;
    match response.chunk_size {
        Some(size) => {
            let bytes = response.body.as_bytes();
            for chunk in bytes.chunks(size.max(1)) {
                socket.write_all(chunk).await?;
                socket.flush().await?;
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        None => socket.write_all(response.body.as_bytes()).await?,
    }
    socket.flush().await?;
    let _ = socket.shutdown().await;
    Ok(())
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

// ---------------------------------------------------------------------------
// Test fixtures
// ---------------------------------------------------------------------------

fn catalog_model(provider: &str, id: &str, api: &str) -> Model {
    Model {
        id: id.into(),
        name: id.into(),
        provider: ProviderId::new(provider),
        api: WireApi::from_wire_name(api).unwrap(),
        base_url: String::new(), // filled in by the test
        reasoning: true,
        input: vec!["text".into(), "image".into()],
        cost: Default::default(),
        context_window: 128_000,
        max_tokens: Some(8192),
        thinking_level_map: serde_json::json!({}),
        compat: serde_json::json!({}),
    }
}

fn request(model: Model) -> CompletionRequest {
    CompletionRequest {
        model,
        system: Some("You are Porcupine.".into()),
        messages: vec![Message::user("hello")],
        tools: vec![],
        max_tokens: Some(1024),
        temperature: None,
        thinking_level: ThinkingLevel::Off,
        session_id: None,
        cache_breakpoints: true,
    }
}

const ANTHROPIC_SSE: &str = "\
event: message_start
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":50,\"output_tokens\":1,\"cache_read_input_tokens\":20,\"cache_creation_input_tokens\":5}}}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello \"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"world\"}}

event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":0}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":12}}

event: message_stop
data: {\"type\":\"message_stop\"}

";

const COMPLETIONS_SSE: &str = "\
data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"thinking...\"}}]}

data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"}}]}

data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" world\"},\"finish_reason\":\"stop\"}]}

data: {\"choices\":[],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":12,\"prompt_tokens_details\":{\"cached_tokens\":20}}}

data: [DONE]

";

const RESPONSES_SSE: &str = "\
event: response.created
data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}

event: response.output_item.added
data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}

event: response.output_text.delta
data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"Hello\"}

event: response.output_text.delta
data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\" world\"}

event: response.output_item.done
data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hello world\"}]}}

event: response.completed
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":50,\"output_tokens\":12,\"input_tokens_details\":{\"cached_tokens\":20}}}}

";

const GOOGLE_SSE: &str = "\
data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hello\"}]},\"index\":0}]}

data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\" world\"}]},\"finishReason\":\"STOP\",\"index\":0}],\"usageMetadata\":{\"promptTokenCount\":50,\"candidatesTokenCount\":12,\"cachedContentTokenCount\":20,\"totalTokenCount\":62}}

";

/// Drain the receiver into a vec (the provider must end the stream).
async fn drain(mut rx: tokio::sync::mpsc::Receiver<StreamEvent>) -> Vec<StreamEvent> {
    let mut out = Vec::new();
    while let Some(ev) = rx.recv().await {
        out.push(ev);
    }
    out
}

// ---------------------------------------------------------------------------
// Attribution over the wire (the hard requirement)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn opencode_go_always_sends_attribution_headers() {
    let server = MockServer::start(vec![MockResponse::sse(COMPLETIONS_SSE)]).await;
    let provider = AiProvider::new(
        ProviderConfig::default()
            .with_api_key("test-key")
            .with_base_url(server.base_url())
            .with_session_id("runtime-session-1"),
    );

    let mut req = request(catalog_model(
        "opencode-go",
        "deepseek-v4-flash",
        "openai-completions",
    ));
    req.model.base_url = server.base_url();
    let events = drain(provider.stream(req).await.unwrap()).await;
    assert!(events.iter().any(|e| matches!(e, StreamEvent::Done { .. })));

    let recorded = server.requests();
    assert_eq!(recorded.len(), 1);
    let r = &recorded[0];
    assert_eq!(r.method, "POST");
    assert_eq!(r.path, "/chat/completions");
    assert_eq!(r.header("x-opencode-session"), Some("runtime-session-1"));
    assert_eq!(r.header("x-opencode-client"), Some("porcupine"));
    assert_eq!(r.header("authorization"), Some("Bearer test-key"));
}

#[tokio::test]
async fn opencode_go_uses_active_request_session_id_for_attribution() {
    let server = MockServer::start(vec![MockResponse::sse(COMPLETIONS_SSE)]).await;
    let provider = AiProvider::new(
        ProviderConfig::default()
            .with_api_key("test-key")
            .with_session_id("runtime-session-1"),
    );

    let mut req = request(catalog_model(
        "opencode-go",
        "deepseek-v4-flash",
        "openai-completions",
    ));
    req.model.base_url = server.base_url();
    req.session_id = Some("live-session-42".into());
    let _ = drain(provider.stream(req).await.unwrap()).await;

    let r = &server.requests()[0];
    assert_eq!(r.header("x-opencode-session"), Some("live-session-42"));
    assert_eq!(r.header("x-opencode-client"), Some("porcupine"));
}

#[tokio::test]
async fn opencode_attribution_never_empty_when_no_session_supplied() {
    let server = MockServer::start(vec![MockResponse::sse(COMPLETIONS_SSE)]).await;
    // No runtime_session_id: the provider generates a UUID fallback.
    let provider = AiProvider::new(ProviderConfig::default().with_api_key("test-key"));
    let mut req = request(catalog_model(
        "opencode",
        "deepseek-v4-flash",
        "openai-completions",
    ));
    req.model.base_url = server.base_url();
    assert!(req.session_id.is_none());
    let _ = drain(provider.stream(req).await.unwrap()).await;

    let r = &server.requests()[0];
    let session = r.header("x-opencode-session").expect("session header");
    assert!(!session.trim().is_empty());
    assert_eq!(session, provider.session_id());
    assert_eq!(r.header("x-opencode-client"), Some("porcupine"));
}

#[tokio::test]
async fn opencode_host_attribution_for_other_provider_name() {
    // Provider is `anthropic` but the base URL host is opencode.ai.
    let server = MockServer::start(vec![MockResponse::sse(ANTHROPIC_SSE)]).await;
    let provider = AiProvider::new(ProviderConfig::default().with_api_key("test-key"));
    let mut req = request(catalog_model("anthropic", "claude-x", "anthropic-messages"));
    req.model.base_url = server.base_url();
    let _ = drain(provider.stream(req).await.unwrap()).await;
    // Local server is 127.0.0.1, not opencode.ai -> no attribution.
    let r = &server.requests()[0];
    assert!(r.header("x-opencode-session").is_none());

    // Direct unit assertion for the opencode.ai host rule.
    let h = crate::attribution_headers("anthropic", "https://opencode.ai/zen/go", None, "rt");
    assert!(h
        .iter()
        .any(|(k, v)| k == "x-opencode-session" && v == "rt"));
}

#[tokio::test]
async fn anthropic_provider_gets_no_attribution_headers() {
    let server = MockServer::start(vec![MockResponse::sse(ANTHROPIC_SSE)]).await;
    let provider = AiProvider::new(ProviderConfig::default().with_api_key("sk-ant-key"));
    let mut req = request(catalog_model("anthropic", "claude-x", "anthropic-messages"));
    req.model.base_url = server.base_url();
    let _ = drain(provider.stream(req).await.unwrap()).await;
    let r = &server.requests()[0];
    assert!(r.header("x-opencode-session").is_none());
    assert!(r.header("x-opencode-client").is_none());
    assert_eq!(r.header("x-api-key"), Some("sk-ant-key"));
    assert_eq!(r.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(r.path, "/v1/messages");
}

// ---------------------------------------------------------------------------
// Full protocol round-trips through the mock server
// ---------------------------------------------------------------------------

#[tokio::test]
async fn anthropic_stream_round_trip_with_split_chunks() {
    let server = MockServer::start(vec![MockResponse::sse(ANTHROPIC_SSE).chunked(17)]).await;
    let provider = AiProvider::new(ProviderConfig::default().with_api_key("k"));
    let mut req = request(catalog_model("anthropic", "claude-x", "anthropic-messages"));
    req.model.base_url = server.base_url();

    let mut rx = provider.stream(req).await.unwrap();
    let collected = collect_stream(&mut rx).await.unwrap();
    assert!(collected.saw_done);
    assert_eq!(collected.message.text(), "Hello world");
    assert_eq!(collected.stop_reason, "stop");
    // Anthropic reports input_tokens as strictly uncached input (disjoint from cache buckets).
    assert_eq!(collected.usage.input_tokens, 50);
    assert_eq!(collected.usage.cache_read_tokens, 20);
    assert_eq!(collected.usage.cache_write_tokens, 5);
    assert_eq!(collected.usage.output_tokens, 12);

    let r = &server.requests()[0];
    let body = r.json();
    assert_eq!(body["model"], "claude-x");
    assert_eq!(body["stream"], true);
    assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(
        body["messages"][0]["content"],
        serde_json::json!([{"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}}])
    );
}

#[tokio::test]
async fn openai_completions_stream_round_trip() {
    let server = MockServer::start(vec![MockResponse::sse(COMPLETIONS_SSE).chunked(23)]).await;
    let provider = AiProvider::new(ProviderConfig::default().with_api_key("k"));
    let mut req = request(catalog_model("openai", "gpt-4o", "openai-completions"));
    req.model.base_url = format!("{}/v1", server.base_url());
    let mut rx = provider.stream(req).await.unwrap();
    let collected = collect_stream(&mut rx).await.unwrap();
    assert!(collected.saw_done);
    assert_eq!(collected.message.text(), "Hello world");
    assert_eq!(collected.message.thinking(), "thinking...");
    assert_eq!(collected.stop_reason, "stop");
    // 50 prompt tokens include 20 cached.
    assert_eq!(collected.usage.input_tokens, 30);
    assert_eq!(collected.usage.cache_read_tokens, 20);

    let r = &server.requests()[0];
    assert_eq!(r.path, "/v1/chat/completions");
    let body = r.json();
    assert_eq!(body["stream_options"]["include_usage"], true);
}

#[tokio::test]
async fn openai_responses_stream_round_trip() {
    let server = MockServer::start(vec![MockResponse::sse(RESPONSES_SSE).chunked(19)]).await;
    let provider = AiProvider::new(ProviderConfig::default().with_api_key("k"));
    let mut req = request(catalog_model("openai", "gpt-5.2", "openai-responses"));
    req.model.base_url = format!("{}/v1", server.base_url());
    let mut rx = provider.stream(req).await.unwrap();
    let collected = collect_stream(&mut rx).await.unwrap();
    assert!(collected.saw_done);
    assert_eq!(collected.message.text(), "Hello world");
    assert_eq!(collected.stop_reason, "stop");
    assert_eq!(collected.usage.input_tokens, 30);
    assert_eq!(collected.usage.cache_read_tokens, 20);

    let r = &server.requests()[0];
    assert_eq!(r.path, "/v1/responses");
    let body = r.json();
    assert_eq!(body["input"][1]["content"][0]["text"], "hello");
}

#[tokio::test]
async fn google_genai_stream_round_trip() {
    let server = MockServer::start(vec![MockResponse::sse(GOOGLE_SSE).chunked(13)]).await;
    let provider = AiProvider::new(ProviderConfig::default().with_api_key("gkey"));
    let mut req = request(catalog_model("google", "gemini-2.5-pro", "google-genai"));
    req.model.base_url = server.base_url();
    let mut rx = provider.stream(req).await.unwrap();
    let collected = collect_stream(&mut rx).await.unwrap();
    assert!(collected.saw_done);
    assert_eq!(collected.message.text(), "Hello world");
    assert_eq!(collected.stop_reason, "stop");
    assert_eq!(collected.usage.input_tokens, 30);
    assert_eq!(collected.usage.cache_read_tokens, 20);

    let r = &server.requests()[0];
    assert_eq!(
        r.path,
        "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse&key=gkey"
    );
    let body = r.json();
    assert_eq!(body["contents"][0]["parts"][0]["text"], "hello");
}

// ---------------------------------------------------------------------------
// Retries / backoff / error normalization
// ---------------------------------------------------------------------------

#[tokio::test]
async fn retries_on_429_then_succeeds() {
    let server = MockServer::start(vec![
        MockResponse::json(429, r#"{"error":{"message":"rate limited"}}"#),
        MockResponse::json(503, r#"{"error":{"message":"overloaded"}}"#),
        MockResponse::sse(ANTHROPIC_SSE),
    ])
    .await;
    let provider = AiProvider::new(
        ProviderConfig::default()
            .with_api_key("k")
            .with_max_retries(3)
            .with_timeout_secs(10),
    );
    let mut req = request(catalog_model("anthropic", "claude-x", "anthropic-messages"));
    req.model.base_url = server.base_url();

    let started = Instant::now();
    let mut rx = provider.stream(req).await.unwrap();
    let collected = collect_stream(&mut rx).await.unwrap();
    let elapsed = started.elapsed();

    assert!(collected.saw_done);
    assert_eq!(collected.message.text(), "Hello world");
    assert_eq!(server.hit_count(), 3);
    // 500ms + 1000ms backoff (with +/-10% jitter) -> at least ~1.35s.
    assert!(
        elapsed >= Duration::from_millis(1300),
        "expected exponential backoff, elapsed {elapsed:?}"
    );
}

#[tokio::test]
async fn retries_exhausted_returns_normalized_error() {
    let server = MockServer::start(vec![MockResponse::json(
        429,
        r#"{"error":{"message":"rate limited for key sk-secret-1234567890"}}"#,
    )])
    .await;
    let provider = AiProvider::new(
        ProviderConfig::default()
            .with_api_key("sk-secret-1234567890")
            .with_max_retries(2)
            .with_timeout_secs(10),
    );
    let mut req = request(catalog_model("anthropic", "claude-x", "anthropic-messages"));
    req.model.base_url = server.base_url();

    let err = provider.stream(req).await.expect_err("expected error");
    match &err {
        porcupine_core::PorcupineError::Provider {
            provider,
            status,
            retryable,
            message,
        } => {
            assert_eq!(provider, "anthropic");
            assert_eq!(*status, Some(429));
            assert!(*retryable);
            assert!(!message.contains("sk-secret-1234567890"), "{message}");
            assert!(message.contains("rate limited"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    // initial + 2 retries
    assert_eq!(server.hit_count(), 3);
}

#[tokio::test]
async fn non_retryable_4xx_fails_fast() {
    let server = MockServer::start(vec![MockResponse::json(
        401,
        r#"{"error":{"message":"invalid api key"}}"#,
    )])
    .await;
    let provider = AiProvider::new(
        ProviderConfig::default()
            .with_api_key("k")
            .with_max_retries(3)
            .with_timeout_secs(10),
    );
    let mut req = request(catalog_model("anthropic", "claude-x", "anthropic-messages"));
    req.model.base_url = server.base_url();

    let started = Instant::now();
    let err = provider.stream(req).await.expect_err("expected error");
    assert!(
        started.elapsed() < Duration::from_millis(400),
        "401 must not retry/backoff"
    );
    assert_eq!(server.hit_count(), 1);
    match err {
        porcupine_core::PorcupineError::Provider {
            status, retryable, ..
        } => {
            assert_eq!(status, Some(401));
            assert!(!retryable);
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn transport_errors_are_retried_then_reported() {
    // Bind and immediately drop to obtain a port that refuses connections.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);

    let provider = AiProvider::new(
        ProviderConfig::default()
            .with_api_key("k")
            .with_max_retries(1)
            .with_timeout_secs(5),
    );
    let mut req = request(catalog_model("anthropic", "claude-x", "anthropic-messages"));
    req.model.base_url = format!("http://{addr}");

    let started = Instant::now();
    let err = provider.stream(req).await.expect_err("expected error");
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(400), "{elapsed:?}");
    assert!(err.is_retryable(), "{err:?}");
    let msg = err.to_string();
    assert!(
        msg.contains("connect") || msg.contains("transport"),
        "{msg}"
    );
    assert!(!msg.contains('k'), "no secrets: {msg}");
}

#[tokio::test]
async fn missing_api_key_is_auth_error_before_any_request() {
    let provider = AiProvider::new(ProviderConfig {
        api_key: None,
        base_url_override: Some("http://127.0.0.1:1".into()),
        runtime_session_id: None,
        timeout_secs: 5,
        max_retries: 0,
        user_agent: None,
    });
    let req = request(catalog_model(
        "zzz-unknown-provider",
        "m",
        "openai-completions",
    ));
    let err = provider.stream(req).await.expect_err("auth error");
    assert!(matches!(err, porcupine_core::PorcupineError::Auth(_)));
    assert!(!err.to_string().contains("sk-"));
}

// ---------------------------------------------------------------------------
// Stream termination semantics
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stream_ends_after_terminal_event() {
    let server = MockServer::start(vec![MockResponse::sse(ANTHROPIC_SSE)]).await;
    let provider = AiProvider::new(ProviderConfig::default().with_api_key("k"));
    let mut req = request(catalog_model("anthropic", "claude-x", "anthropic-messages"));
    req.model.base_url = server.base_url();
    let events = drain(provider.stream(req).await.unwrap()).await;
    let terminal_count = events
        .iter()
        .filter(|e| matches!(e, StreamEvent::Done { .. } | StreamEvent::Error { .. }))
        .count();
    assert_eq!(terminal_count, 1, "exactly one terminal event: {events:?}");
    assert!(matches!(events.last(), Some(StreamEvent::Done { .. })));
}

#[tokio::test]
async fn stream_error_event_terminates_the_stream() {
    let sse = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"boom\"}}\n\n";
    let server = MockServer::start(vec![MockResponse::sse(sse)]).await;
    let provider = AiProvider::new(ProviderConfig::default().with_api_key("k"));
    let mut req = request(catalog_model("anthropic", "claude-x", "anthropic-messages"));
    req.model.base_url = server.base_url();
    let events = drain(provider.stream(req).await.unwrap()).await;
    assert!(matches!(events.last(), Some(StreamEvent::Error { .. })));
    let terminal_count = events.iter().filter(|e| e.is_terminal()).count();
    assert_eq!(terminal_count, 1);
}

#[tokio::test]
async fn http_error_body_is_used_for_message() {
    let server = MockServer::start(vec![MockResponse::json(
        400,
        r#"{"error":{"message":"max_tokens: 999999 > 8192","type":"invalid_request_error"}}"#,
    )])
    .await;
    let provider = AiProvider::new(
        ProviderConfig::default()
            .with_api_key("k")
            .with_max_retries(0),
    );
    let mut req = request(catalog_model("anthropic", "claude-x", "anthropic-messages"));
    req.model.base_url = server.base_url();
    let err = provider.stream(req).await.err().unwrap();
    let msg = err.to_string();
    assert!(msg.contains("max_tokens: 999999 > 8192"), "{msg}");
    assert!(msg.contains("400"), "{msg}");
}

// ---------------------------------------------------------------------------
// SSE decoder against real HTTP chunked delivery
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sse_decoder_handles_byte_by_byte_network_chunks() {
    let server = MockServer::start(vec![MockResponse::sse(ANTHROPIC_SSE).chunked(1)]).await;
    let provider = AiProvider::new(ProviderConfig::default().with_api_key("k"));
    let mut req = request(catalog_model("anthropic", "claude-x", "anthropic-messages"));
    req.model.base_url = server.base_url();
    let mut rx = provider.stream(req).await.unwrap();
    let collected = collect_stream(&mut rx).await.unwrap();
    assert!(collected.saw_done);
    assert_eq!(collected.message.text(), "Hello world");
    assert_eq!(collected.usage.cache_read_tokens, 20);

    // And the pure decoder agrees for the same body.
    let events = crate::decode_sse(ANTHROPIC_SSE);
    assert_eq!(events.len(), 7);
    let mut decoder = SseDecoder::new();
    let mut from_bytes = Vec::new();
    for b in ANTHROPIC_SSE.as_bytes() {
        from_bytes.extend(decoder.push(std::str::from_utf8(&[*b]).unwrap_or("")));
    }
    from_bytes.extend(decoder.finish());
    assert_eq!(from_bytes.len(), 7);
}

// ---------------------------------------------------------------------------
// Catalog → request wiring
// ---------------------------------------------------------------------------

#[tokio::test]
async fn builtin_catalog_model_drives_request_body() {
    let catalog = ModelCatalog::builtin();
    let mut model = catalog
        .find(Some("anthropic"), "claude-fable-5")
        .expect("builtin model");
    let server = MockServer::start(vec![MockResponse::sse(ANTHROPIC_SSE)]).await;
    model.base_url = server.base_url();

    let provider = AiProvider::new(ProviderConfig::default().with_api_key("k"));
    let mut req = request(model);
    req.thinking_level = ThinkingLevel::High;
    req.cache_breakpoints = true;
    let _ = drain(provider.stream(req).await.unwrap()).await;

    let body = server.requests()[0].json();
    // forceAdaptiveThinking model -> adaptive thinking + effort
    assert_eq!(body["thinking"]["type"], "adaptive");
    assert!(body["output_config"]["effort"].is_string());
    assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
    // The explicit request budget wins over the model cap.
    assert_eq!(body["max_tokens"], 1024);
}

#[tokio::test]
async fn catalog_opencode_go_anthropic_model_sends_attribution_and_thinking() {
    let catalog = ModelCatalog::builtin();
    let mut model = catalog
        .find(Some("opencode-go"), "minimax-m3")
        .expect("opencode-go anthropic model");
    let server = MockServer::start(vec![MockResponse::sse(ANTHROPIC_SSE)]).await;
    model.base_url = server.base_url();

    let provider = AiProvider::new(ProviderConfig::default().with_api_key("k"));
    let mut req = request(model);
    req.thinking_level = ThinkingLevel::High;
    let _ = drain(provider.stream(req).await.unwrap()).await;

    let r = &server.requests()[0];
    assert_eq!(r.header("x-opencode-session"), Some(provider.session_id()));
    assert_eq!(r.header("x-opencode-client"), Some("porcupine"));
    let body = r.json();
    assert_eq!(body["thinking"]["type"], "enabled");
    assert!(body["thinking"]["budget_tokens"].as_u64().unwrap() >= 1024);
}

#[tokio::test]
async fn catalog_deepseek_model_replays_reasoning_content_field() {
    let catalog = ModelCatalog::builtin();
    let mut model = catalog
        .find(Some("opencode-go"), "deepseek-v4-flash")
        .expect("deepseek model");
    let server = MockServer::start(vec![MockResponse::sse(COMPLETIONS_SSE)]).await;
    model.base_url = server.base_url();

    let provider = AiProvider::new(ProviderConfig::default().with_api_key("k"));
    let mut req = request(model);
    req.thinking_level = ThinkingLevel::High;
    req.messages = vec![
        Message::user("hi"),
        Message::assistant(vec![
            porcupine_core::ContentBlock::Thinking {
                thinking: "prior reasoning".into(),
                signature: Some("reasoning_content".into()),
                redacted: None,
            },
            porcupine_core::ContentBlock::text("prior answer"),
        ]),
    ];
    let _ = drain(provider.stream(req).await.unwrap()).await;

    let body = server.requests()[0].json();
    assert_eq!(body["thinking"]["type"], "enabled");
    assert_eq!(body["messages"][2]["reasoning_content"], "prior reasoning");
    assert_eq!(body["messages"][2]["content"], "prior answer");
}

#[tokio::test]
async fn base_url_override_wins_over_model_base_url() {
    let server = MockServer::start(vec![MockResponse::sse(ANTHROPIC_SSE)]).await;
    let provider = AiProvider::new(
        ProviderConfig::default()
            .with_api_key("k")
            .with_base_url(server.base_url()),
    );
    let mut model = catalog_model("anthropic", "claude-x", "anthropic-messages");
    model.base_url = "https://should-not-be-used.invalid".into();
    let req = request(model);
    let _ = drain(provider.stream(req).await.unwrap()).await;
    assert_eq!(server.hit_count(), 1);
}
