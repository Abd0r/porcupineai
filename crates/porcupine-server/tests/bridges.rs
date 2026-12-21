//! Bridge adapter integration tests.
//!
//! Every network assertion runs against a local axum mock server bound to
//! `127.0.0.1:0` — no test ever reaches the public internet. Subprocess
//! adapters (iMessage `osascript`, Voice `say`) are driven by temp stub
//! scripts injected through `options` so the suite runs on any OS.

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use porcupine_core::{BridgeConfig, BridgesConfig, ToolOutput};
use porcupine_server::bridges::{
    applescript_escape, build_send_script, BridgeManager, BRIDGE_ORDER,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ---------------------------------------------------------------------------
// mock server helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    path: String,
    query: HashMap<String, String>,
    authorization: Option<String>,
    body: String,
}

#[derive(Default)]
struct MockState {
    requests: Mutex<Vec<Recorded>>,
    /// Messages returned by the Discord list endpoint (newest-first).
    discord_messages: Mutex<Vec<Value>>,
    /// Updates returned by the Telegram getUpdates endpoint.
    telegram_updates: Mutex<Vec<Value>>,
    /// Rows returned by the email list endpoint.
    email_rows: Mutex<Vec<Value>>,
    /// Posts returned by the X recent-search endpoint.
    x_posts: Mutex<Vec<Value>>,
    /// Transcript returned by the STT endpoint.
    transcript: Mutex<String>,
    /// Discord message id returned by the create endpoint.
    discord_created_id: Mutex<String>,
}

impl MockState {
    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }
    fn record(&self, r: Recorded) {
        self.requests.lock().unwrap().push(r);
    }
}

fn push_request(
    state: &MockState,
    method: &str,
    path: &str,
    query: HashMap<String, String>,
    headers: &HeaderMap,
    body: &[u8],
    body_str: Option<&str>,
) {
    state.record(Recorded {
        method: method.to_string(),
        path: path.to_string(),
        query,
        authorization: headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        body: body_str
            .map(str::to_string)
            .unwrap_or_else(|| String::from_utf8_lossy(body).to_string()),
    });
}

async fn discord_create(
    State(state): State<Arc<MockState>>,
    AxumPath(channel): AxumPath<String>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> impl IntoResponse {
    push_request(
        &state,
        "POST",
        &format!("/api/v10/channels/{channel}/messages"),
        q,
        &headers,
        &body,
        std::str::from_utf8(&body).ok(),
    );
    let id = state.discord_created_id.lock().unwrap().clone();
    (StatusCode::OK, Json(json!({ "id": id, "content": "ok" })))
}

async fn discord_list(
    State(state): State<Arc<MockState>>,
    AxumPath(channel): AxumPath<String>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    push_request(
        &state,
        "GET",
        &format!("/api/v10/channels/{channel}/messages"),
        q,
        &headers,
        b"",
        None,
    );
    let rows = state.discord_messages.lock().unwrap().clone();
    Json(Value::Array(rows))
}

async fn telegram_send(
    State(state): State<Arc<MockState>>,
    AxumPath(token): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    push_request(
        &state,
        "POST",
        &format!("/bot{token}/sendMessage"),
        HashMap::new(),
        &headers,
        &body,
        std::str::from_utf8(&body).ok(),
    );
    Json(json!({ "ok": true, "result": { "message_id": 77 } }))
}

async fn telegram_updates(
    State(state): State<Arc<MockState>>,
    AxumPath(token): AxumPath<String>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    push_request(
        &state,
        "GET",
        &format!("/bot{token}/getUpdates"),
        q,
        &headers,
        b"",
        None,
    );
    let rows = state.telegram_updates.lock().unwrap().clone();
    Json(json!({ "ok": true, "result": rows }))
}

async fn email_send(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    push_request(
        &state,
        "POST",
        "/email/send",
        HashMap::new(),
        &headers,
        &body,
        std::str::from_utf8(&body).ok(),
    );
    Json(json!({ "id": "msg-1" }))
}

async fn email_list(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    push_request(&state, "GET", "/email/list", q, &headers, b"", None);
    let rows = state.email_rows.lock().unwrap().clone();
    Json(Value::Array(rows))
}

async fn x_post_tweet(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    push_request(
        &state,
        "POST",
        "/2/tweets",
        HashMap::new(),
        &headers,
        &body,
        std::str::from_utf8(&body).ok(),
    );
    Json(json!({ "data": { "id": "tweet-123", "text": "ok" } }))
}

async fn x_search(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    push_request(
        &state,
        "GET",
        "/2/tweets/search/recent",
        q,
        &headers,
        b"",
        None,
    );
    let rows = state.x_posts.lock().unwrap().clone();
    Json(json!({ "data": rows }))
}

async fn stt(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    push_request(
        &state,
        "POST",
        "/stt",
        HashMap::new(),
        &headers,
        &body,
        None,
    );
    let text = state.transcript.lock().unwrap().clone();
    Json(json!({ "text": text }))
}

/// Start the mock server and return `(state, base_url, join_handle)`.
async fn start_mock() -> (Arc<MockState>, String, tokio::task::JoinHandle<()>) {
    let state = Arc::new(MockState::default());
    let app = Router::new()
        .route(
            "/api/v10/channels/{channel}/messages",
            post(discord_create).get(discord_list),
        )
        .route("/bot{token}/sendMessage", post(telegram_send))
        .route("/bot{token}/getUpdates", get(telegram_updates))
        .route("/email/send", post(email_send))
        .route("/email/list", get(email_list))
        .route("/2/tweets", post(x_post_tweet))
        .route("/2/tweets/search/recent", get(x_search))
        .route("/stt", post(stt))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (state, format!("http://{addr}"), handle)
}

fn base_cfg(base: &str) -> BridgeConfig {
    BridgeConfig {
        enabled: true,
        base_url: Some(base.to_string()),
        ..BridgeConfig::default()
    }
}

fn tool_ctx() -> porcupine_core::ToolContext {
    porcupine_core::ToolContext::new("test-session", std::env::temp_dir())
}

fn as_service_tool<'a>(
    tools: &'a [Arc<dyn porcupine_core::ToolTrait>],
    name: &str,
) -> &'a Arc<dyn porcupine_core::ToolTrait> {
    tools
        .iter()
        .find(|t| t.definition().name == name)
        .unwrap_or_else(|| panic!("tool {name} missing"))
}

fn expect_error(out: ToolOutput) -> String {
    assert!(
        out.is_error,
        "expected is_error output, got: {}",
        out.content
    );
    out.content
}

fn write_stub(dir: &std::path::Path, name: &str, script: &str) -> String {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    let tmp = dir.join(format!(".{name}.tmp"));
    {
        let mut f = std::fs::File::create(&tmp).unwrap();
        f.write_all(script.as_bytes()).unwrap();
        f.sync_all().unwrap();
        let mut perms = f.metadata().unwrap().permissions();
        perms.set_mode(0o755);
        f.set_permissions(perms).unwrap();
    }
    std::fs::rename(&tmp, &path).unwrap();
    path.display().to_string()
}

// ---------------------------------------------------------------------------
// 1. default (unconfigured) manager
// ---------------------------------------------------------------------------

#[tokio::test]
async fn default_manager_is_fail_closed() {
    let manager = BridgeManager::from_config(&BridgesConfig::default());
    let statuses = manager.statuses();
    assert_eq!(statuses.len(), 6);
    assert_eq!(
        statuses.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        BRIDGE_ORDER.to_vec()
    );
    for status in &statuses {
        assert!(!status.configured, "{} should be unconfigured", status.name);
        assert!(!status.active, "{} should be inactive", status.name);
        assert!(!status.detail.is_empty());
    }
    assert!(!manager.any_configured());
    assert_eq!(manager.list().len(), 6);

    // Tools exist and degrade cleanly instead of panicking.
    let tools = manager.tools();
    let names: Vec<String> = tools.iter().map(|t| t.definition().name).collect();
    assert_eq!(names, vec!["email", "x", "voice", "discord"]);

    let ctx = tool_ctx();
    let email = as_service_tool(&tools, "email")
        .execute(
            json!({ "action": "send", "to": "a@b.c", "body": "hi" }),
            &ctx,
        )
        .await
        .unwrap();
    let msg = expect_error(email);
    assert!(msg.contains("bridges.email"), "{msg}");

    let x = as_service_tool(&tools, "x")
        .execute(json!({ "action": "post", "text": "hi" }), &ctx)
        .await
        .unwrap();
    assert!(expect_error(x).contains("bridges.x"));

    let voice = as_service_tool(&tools, "voice")
        .execute(json!({ "action": "speak", "text": "hi" }), &ctx)
        .await
        .unwrap();
    assert!(expect_error(voice).contains("bridges.voice"));

    // No polling tasks and a clean shutdown when nothing is enabled.
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let manager = Arc::new(manager);
    let handles = manager.start_polling(tx);
    assert!(handles.is_empty());
    manager.shutdown().await;
}

// ---------------------------------------------------------------------------
// 2. discord
// ---------------------------------------------------------------------------

#[tokio::test]
async fn discord_sends_polls_and_dedupes() {
    let (mock, base, server) = start_mock().await;
    *mock.discord_created_id.lock().unwrap() = "555000111".to_string();
    *mock.discord_messages.lock().unwrap() = vec![
        json!({
            "id": "m3",
            "content": "newest",
            "author": { "username": "alice" },
            "timestamp": "2024-05-01T10:00:00.000Z"
        }),
        json!({
            "id": "m2",
            "content": "middle",
            "author": { "username": "bob" },
            "timestamp": "2024-05-01T09:59:00.000Z"
        }),
    ];

    let cfg = BridgesConfig {
        enabled: true,
        discord: BridgeConfig {
            enabled: true,
            token: Some("discord-bot-token-abc".to_string()),
            allow: vec!["chan-1".to_string()],
            options: [("poll_limit".to_string(), "5".to_string())]
                .into_iter()
                .collect(),
            ..base_cfg(&base)
        },
        ..BridgesConfig::default()
    };
    let manager = BridgeManager::from_config(&cfg);
    assert!(manager.any_configured());
    let discord = manager.get("discord").expect("discord adapter");
    assert!(discord.is_configured());

    // send -> POST /api/v10/channels/chan-1/messages with Bot auth + JSON body
    let id = manager
        .send("discord", "chan-1", "hello discord")
        .await
        .unwrap();
    assert_eq!(id, "555000111");
    let reqs = mock.requests();
    let sent = reqs
        .iter()
        .find(|r| r.method == "POST" && r.path == "/api/v10/channels/chan-1/messages")
        .expect("discord POST recorded");
    assert_eq!(
        sent.authorization.as_deref(),
        Some("Bot discord-bot-token-abc")
    );
    let payload: Value = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(payload["content"], "hello discord");

    // allowlist: a channel outside `allow` is rejected before any request
    let before = mock.requests().len();
    let err = manager
        .send("discord", "chan-999", "nope")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("allowlist"), "{err}");
    assert_eq!(
        mock.requests().len(),
        before,
        "no request for blocked target"
    );

    // poll -> GET messages?limit=5, oldest-first, then dedupe on second poll
    let first = manager.poll("discord").await.unwrap();
    assert_eq!(first.len(), 2);
    assert_eq!(first[0].id, "m2");
    assert_eq!(first[0].sender, "bob");
    assert_eq!(first[1].text, "newest");
    assert!(first[1].timestamp.is_some());
    let poll_req = mock
        .requests()
        .into_iter()
        .rfind(|r| r.method == "GET" && r.path == "/api/v10/channels/chan-1/messages")
        .expect("discord GET recorded");
    assert_eq!(poll_req.query.get("limit").map(String::as_str), Some("5"));

    let second = manager.poll("discord").await.unwrap();
    assert!(second.is_empty(), "duplicate messages must be skipped");

    // a genuinely new message still comes through
    mock.discord_messages.lock().unwrap().insert(
        0,
        json!({ "id": "m4", "content": "fresh", "author": { "username": "carol" } }),
    );
    let third = manager.poll("discord").await.unwrap();
    assert_eq!(third.len(), 1);
    assert_eq!(third[0].id, "m4");

    manager.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn discord_status_never_leaks_the_token() {
    let cfg = BridgesConfig {
        enabled: true,
        discord: BridgeConfig {
            enabled: true,
            token: Some("discord-super-secret-token".to_string()),
            base_url: Some("http://127.0.0.1:1".to_string()),
            ..BridgeConfig::default()
        },
        ..BridgesConfig::default()
    };
    let manager = BridgeManager::from_config(&cfg);
    let status = manager
        .statuses()
        .into_iter()
        .find(|s| s.name == "discord")
        .unwrap();
    assert!(status.configured);
    let json = serde_json::to_string(&status).unwrap();
    assert!(!json.contains("discord-super-secret-token"), "{json}");
}

// ---------------------------------------------------------------------------
// 3. telegram
// ---------------------------------------------------------------------------

#[tokio::test]
async fn telegram_send_poll_and_offset_advance() {
    let (mock, base, server) = start_mock().await;
    *mock.telegram_updates.lock().unwrap() = vec![
        json!({
            "update_id": 100,
            "message": {
                "message_id": 5,
                "chat": { "id": -1001234 },
                "from": { "username": "alice" },
                "text": "first",
                "date": 1_700_000_000
            }
        }),
        json!({
            "update_id": 101,
            "message": {
                "message_id": 6,
                "chat": { "id": -1001234 },
                "from": { "first_name": "Bob" },
                "text": "second",
                "date": 1_700_000_060
            }
        }),
    ];

    let cfg = BridgesConfig {
        enabled: true,
        telegram: BridgeConfig {
            enabled: true,
            token: Some("123456:TELEGRAM-SECRET-TOKEN".to_string()),
            allow: vec!["-1001234".to_string()],
            ..base_cfg(&base)
        },
        ..BridgesConfig::default()
    };
    let manager = BridgeManager::from_config(&cfg);

    let id = manager.send("telegram", "-1001234", "hi tg").await.unwrap();
    assert_eq!(id, "77");
    let sent = mock
        .requests()
        .into_iter()
        .find(|r| r.path == "/bot123456:TELEGRAM-SECRET-TOKEN/sendMessage")
        .expect("telegram sendMessage recorded");
    let payload: Value = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(payload["chat_id"], "-1001234");
    assert_eq!(payload["text"], "hi tg");

    let updates = manager.poll("telegram").await.unwrap();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].id, "-1001234:5");
    assert_eq!(updates[0].sender, "alice");
    assert_eq!(updates[0].text, "first");
    assert_eq!(updates[1].sender, "Bob");
    assert!(updates[0].timestamp.is_some());

    // Second poll must request offset = last_update_id + 1
    let _ = manager.poll("telegram").await.unwrap();
    let offsets: Vec<String> = mock
        .requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/getUpdates"))
        .filter_map(|r| r.query.get("offset").cloned())
        .collect();
    assert_eq!(offsets, vec!["0".to_string(), "102".to_string()]);

    // Token never appears in the status payload.
    let status = manager
        .statuses()
        .into_iter()
        .find(|s| s.name == "telegram")
        .unwrap();
    let json = serde_json::to_string(&status).unwrap();
    assert!(!json.contains("TELEGRAM-SECRET-TOKEN"), "{json}");
    assert!(status.detail.contains("api.telegram.org") || status.detail.contains("127.0.0.1"));

    manager.shutdown().await;
    server.abort();
}

// ---------------------------------------------------------------------------
// 4. email
// ---------------------------------------------------------------------------

#[tokio::test]
async fn email_send_and_list_round_trip() {
    let (mock, base, server) = start_mock().await;
    *mock.email_rows.lock().unwrap() = vec![
        json!({
            "id": "mail-2",
            "from": "bob@example.com",
            "subject": "Invoice",
            "body": "See attached",
            "date": "2024-06-01T12:00:00Z"
        }),
        json!({
            "id": "mail-1",
            "from": "alice@example.com",
            "subject": "Hello",
            "body": "first",
            "date": "2024-05-31T12:00:00Z"
        }),
    ];

    let cfg = BridgesConfig {
        enabled: true,
        email: BridgeConfig {
            enabled: true,
            token: Some("email-gateway-token".to_string()),
            options: [
                ("from".to_string(), "porcupine@example.com".to_string()),
                ("to".to_string(), "default@example.com".to_string()),
            ]
            .into_iter()
            .collect(),
            ..base_cfg(&base)
        },
        ..BridgesConfig::default()
    };
    let manager = BridgeManager::from_config(&cfg);
    let email = manager.email();
    assert!(manager.get("email").unwrap().is_configured());

    let id = manager
        .send(
            "email",
            "carol@example.com",
            "Quarterly report\nnumbers inside",
        )
        .await
        .unwrap();
    assert_eq!(id, "msg-1");
    let sent = mock
        .requests()
        .into_iter()
        .find(|r| r.path == "/email/send")
        .expect("email send recorded");
    assert_eq!(sent.method, "POST");
    assert_eq!(
        sent.authorization.as_deref(),
        Some("Bearer email-gateway-token")
    );
    let payload: Value = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(payload["to"], "carol@example.com");
    assert_eq!(payload["from"], "porcupine@example.com");
    // Subject defaults to the first line of the body.
    assert_eq!(payload["subject"], "Quarterly report");
    assert_eq!(payload["body"], "Quarterly report\nnumbers inside");

    // list (poll) maps rows to BridgeMessage: sender=from, text=subject\nbody
    let listed = manager.poll("email").await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].sender, "bob@example.com");
    assert_eq!(listed[0].text, "Invoice\nSee attached");
    assert!(listed[0].timestamp.is_some());
    let list_req = mock
        .requests()
        .into_iter()
        .find(|r| r.path == "/email/list")
        .unwrap();
    assert_eq!(
        list_req.authorization.as_deref(),
        Some("Bearer email-gateway-token")
    );

    // The cursor advanced, so the next list call sends `since=<last id>`.
    let _ = email.list_messages(Some(5)).await.unwrap();
    let since = mock
        .requests()
        .into_iter()
        .rfind(|r| r.path == "/email/list" && r.query.contains_key("since"))
        .and_then(|r| r.query.get("since").cloned());
    assert_eq!(since.as_deref(), Some("mail-1"));

    // The email tool drives the same adapter.
    let tools = manager.tools();
    let ctx = tool_ctx();
    let out = as_service_tool(&tools, "email")
        .execute(
            json!({ "action": "send", "to": "dave@example.com", "body": "from tool" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("msg-1"), "{}", out.content);

    manager.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn email_unconfigured_tool_points_at_settings() {
    let manager = BridgeManager::from_config(&BridgesConfig::default());
    let tools = manager.tools();
    let out = as_service_tool(&tools, "email")
        .execute(json!({ "action": "list" }), &tool_ctx())
        .await
        .unwrap();
    let msg = expect_error(out);
    assert!(msg.contains("bridges.email"), "{msg}");
    assert!(msg.contains("base_url"), "{msg}");
}

// ---------------------------------------------------------------------------
// 5. x
// ---------------------------------------------------------------------------

#[tokio::test]
async fn x_post_search_and_status() {
    let (mock, base, server) = start_mock().await;
    *mock.x_posts.lock().unwrap() = vec![
        json!({ "id": "1", "text": "rust bridges", "author_id": "9" }),
        json!({ "id": "2", "text": "parity sprint" }),
    ];

    let cfg = BridgesConfig {
        enabled: true,
        x: BridgeConfig {
            enabled: true,
            token: Some("x-bearer-token-value".to_string()),
            ..base_cfg(&base)
        },
        ..BridgesConfig::default()
    };
    let manager = BridgeManager::from_config(&cfg);
    let x = manager.x();
    assert!(manager.get("x").unwrap().is_configured());
    let status = manager.get("x").unwrap().status();
    assert!(status.configured);
    assert!(
        status.detail.contains("post/search adapter"),
        "{}",
        status.detail
    );
    assert!(!serde_json::to_string(&status)
        .unwrap()
        .contains("x-bearer-token-value"));

    let id = manager.send("x", "", "hello from rust").await.unwrap();
    assert_eq!(id, "tweet-123");
    let sent = mock
        .requests()
        .into_iter()
        .find(|r| r.path == "/2/tweets")
        .expect("tweet POST recorded");
    assert_eq!(sent.method, "POST");
    assert_eq!(
        sent.authorization.as_deref(),
        Some("Bearer x-bearer-token-value")
    );
    let payload: Value = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(payload["text"], "hello from rust");

    let posts = x.search("rust lang").await.unwrap();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0].id, "1");
    assert_eq!(posts[0].text, "rust bridges");
    assert_eq!(posts[0].author_id.as_deref(), Some("9"));
    let search = mock
        .requests()
        .into_iter()
        .find(|r| r.path == "/2/tweets/search/recent")
        .expect("search GET recorded");
    assert_eq!(
        search.query.get("query").map(String::as_str),
        Some("rust lang")
    );
    assert_eq!(
        search.query.get("max_results").map(String::as_str),
        Some("10")
    );

    // X exposes no inbound polling surface.
    assert!(manager.poll("x").await.unwrap().is_empty());

    // The x tool posts through the same adapter.
    let tools = manager.tools();
    let out = as_service_tool(&tools, "x")
        .execute(
            json!({ "action": "post", "text": "tool tweet" }),
            &tool_ctx(),
        )
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("tweet-123"), "{}", out.content);

    manager.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn x_unconfigured_tool_is_clean() {
    let manager = BridgeManager::from_config(&BridgesConfig::default());
    let tools = manager.tools();
    let out = as_service_tool(&tools, "x")
        .execute(json!({ "action": "search", "query": "rust" }), &tool_ctx())
        .await
        .unwrap();
    let msg = expect_error(out);
    assert!(msg.contains("bridges.x"), "{msg}");
}

// ---------------------------------------------------------------------------
// 6. voice
// ---------------------------------------------------------------------------

#[tokio::test]
async fn voice_speak_uses_injected_say_binary_and_transcribe_posts_to_stt() {
    let (mock, base, server) = start_mock().await;
    *mock.transcript.lock().unwrap() = "hello from the mock transcriber".to_string();

    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("spoken.txt");
    // Stub `say`: append every argument to a log file, echo them back.
    let say_bin = write_stub(
        dir.path(),
        "fake-say.sh",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nprintf '%s' \"$*\"\n",
            log.display()
        ),
    );

    let cfg = BridgesConfig {
        enabled: true,
        voice: BridgeConfig {
            enabled: true,
            token: Some("stt-token".to_string()),
            options: [("say_bin".to_string(), say_bin)].into_iter().collect(),
            ..base_cfg(&base)
        },
        ..BridgesConfig::default()
    };
    let manager = BridgeManager::from_config(&cfg);
    let voice = manager.voice();
    assert!(manager.get("voice").unwrap().is_configured());
    assert!(voice.tts_available());
    assert!(voice.stt_available());

    let ack = manager.send("voice", "", "hello world").await.unwrap();
    assert!(ack.contains("hello world"), "{ack}");
    let spoken = std::fs::read_to_string(&log).unwrap();
    assert!(spoken.contains("hello world"), "{spoken}");

    // STT: POST /stt with the file bytes and a bearer token.
    let audio = dir.path().join("sample.wav");
    std::fs::write(&audio, b"RIFFxxxxWAVEfmt ").unwrap();
    let text = voice
        .transcribe_file(&audio.display().to_string())
        .await
        .unwrap();
    assert_eq!(text, "hello from the mock transcriber");
    let stt = mock
        .requests()
        .into_iter()
        .find(|r| r.path == "/stt")
        .expect("stt POST recorded");
    assert_eq!(stt.method, "POST");
    assert_eq!(stt.authorization.as_deref(), Some("Bearer stt-token"));
    assert_eq!(stt.body, "RIFFxxxxWAVEfmt ");

    // The voice tool speaks through the injected binary.
    let tools = manager.tools();
    let out = as_service_tool(&tools, "voice")
        .execute(
            json!({ "action": "speak", "text": "second phrase" }),
            &tool_ctx(),
        )
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    let spoken = std::fs::read_to_string(&log).unwrap();
    assert!(spoken.contains("second phrase"), "{spoken}");

    // The voice tool transcribes a file relative to ctx.cwd.
    let out = as_service_tool(&tools, "voice")
        .execute(
            json!({ "action": "transcribe", "path": audio.display().to_string() }),
            &tool_ctx(),
        )
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains("hello from the mock transcriber"),
        "{}",
        out.content
    );

    manager.shutdown().await;
    server.abort();
}

#[test]
fn voice_status_reports_tts_unavailable_when_no_say_binary() {
    let cfg = BridgesConfig {
        enabled: true,
        voice: BridgeConfig {
            enabled: true,
            options: [(
                "say_bin".to_string(),
                "/definitely/not/here/say".to_string(),
            )]
            .into_iter()
            .collect(),
            ..BridgeConfig::default()
        },
        ..BridgesConfig::default()
    };
    let manager = BridgeManager::from_config(&cfg);
    let status = manager
        .statuses()
        .into_iter()
        .find(|s| s.name == "voice")
        .unwrap();
    assert!(!status.configured, "{}", status.detail);
    assert!(
        status.detail.contains("TTS unavailable"),
        "{}",
        status.detail
    );
}

#[tokio::test]
async fn voice_tool_unconfigured_errors_cleanly() {
    let manager = BridgeManager::from_config(&BridgesConfig::default());
    let tools = manager.tools();
    let out = as_service_tool(&tools, "voice")
        .execute(
            json!({ "action": "transcribe", "path": "/tmp/nope.wav" }),
            &tool_ctx(),
        )
        .await
        .unwrap();
    let msg = expect_error(out);
    assert!(msg.contains("bridges.voice"), "{msg}");
}

// ---------------------------------------------------------------------------
// 7. iMessage
// ---------------------------------------------------------------------------

#[test]
fn imessage_status_is_graceful_when_nothing_is_available() {
    let cfg = BridgesConfig {
        enabled: true,
        imessage: BridgeConfig {
            enabled: true,
            options: [(
                "osascript_bin".to_string(),
                "/definitely/not/here/osascript".to_string(),
            )]
            .into_iter()
            .collect(),
            ..BridgeConfig::default()
        },
        ..BridgesConfig::default()
    };
    let manager = BridgeManager::from_config(&cfg);
    let status = manager
        .statuses()
        .into_iter()
        .find(|s| s.name == "imessage")
        .unwrap();
    assert!(!status.configured, "{}", status.detail);
    assert!(status.detail.starts_with("imessage:"), "{}", status.detail);
    assert!(
        status.detail.contains("Messages.app unavailable"),
        "{}",
        status.detail
    );
    // Polling degrades to an empty list rather than an error.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let polled = rt.block_on(manager.poll("imessage")).unwrap();
    assert!(polled.is_empty());
}

#[test]
fn applescript_escaping_handles_quotes_backslashes_and_newlines() {
    assert_eq!(applescript_escape("plain"), "plain");
    assert_eq!(applescript_escape(r#"say "hi""#), r#"say \"hi\""#);
    assert_eq!(applescript_escape(r"back\slash"), r"back\\slash");
    assert_eq!(applescript_escape("line1\nline2"), "line1\\nline2");
    assert_eq!(applescript_escape("line1\r\nline2"), "line1\\nline2");
    let script = build_send_script("+15551234567", r#"a "quoted" line"#);
    assert!(script.contains(r#""+15551234567""#), "{script}");
    assert!(script.contains(r#"a \"quoted\" line"#), "{script}");
    assert!(
        !script.contains('\n'),
        "script must stay single-line: {script}"
    );
}

#[tokio::test]
async fn imessage_send_runs_the_injected_osascript() {
    let dir = tempfile::tempdir().unwrap();
    // Stub `osascript` records its argv (which carries the AppleScript) and
    // prints an ack.
    let log = dir.path().join("osascript.log");
    let stub = write_stub(
        dir.path(),
        "fake-osascript.sh",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nprintf 'sent-ok'\n",
            log.display()
        ),
    );

    let cfg = BridgesConfig {
        enabled: true,
        imessage: BridgeConfig {
            enabled: true,
            allow: vec!["+15551234567".to_string()],
            options: [("osascript_bin".to_string(), stub)].into_iter().collect(),
            ..BridgeConfig::default()
        },
        ..BridgesConfig::default()
    };
    let manager = BridgeManager::from_config(&cfg);
    assert!(manager.get("imessage").unwrap().is_configured());

    // Linux CI can transiently return ETXTBSY (os error 26) if a sibling test
    // thread forks while the stub script inode was just closed.
    let mut ack = None;
    for attempt in 0..5 {
        match manager
            .send("imessage", "+15551234567", "hello \"imessage\"")
            .await
        {
            Ok(v) => {
                ack = Some(v);
                break;
            }
            Err(e) if attempt < 4 && e.to_string().contains("Text file busy") => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("unexpected imessage send error: {e}"),
        }
    }
    let ack = ack.unwrap();
    assert_eq!(ack, "sent-ok");
    let recorded = std::fs::read_to_string(&log).unwrap();
    assert!(recorded.contains("-e"), "{recorded}");
    assert!(
        recorded.contains("tell application \"Messages\""),
        "{recorded}"
    );
    assert!(recorded.contains("+15551234567"), "{recorded}");
    assert!(recorded.contains(r#"hello \"imessage\""#), "{recorded}");

    // Allowlist still applies with an injected binary.
    let err = manager
        .send("imessage", "+19999999999", "blocked")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("allowlist"), "{err}");

    manager.shutdown().await;
}

#[tokio::test]
async fn imessage_poll_reads_rows_from_an_injected_sqlite3() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("chat.db");
    std::fs::write(&db, b"not really a database").unwrap();
    // Stub sqlite3: print two rows using the unit-separator layout.
    let stub = write_stub(
        dir.path(),
        "fake-sqlite3.sh",
        "#!/bin/sh\nprintf '7\\037+15551234567\\037hello there\\037700000000000000000\\n'\n\
         printf '8\\037bob@example.com\\037second message\\037700000001000000000\\n'\n",
    );

    let cfg = BridgesConfig {
        enabled: true,
        imessage: BridgeConfig {
            enabled: true,
            options: [
                ("osascript_bin".to_string(), stub.clone()),
                ("sqlite3_bin".to_string(), stub),
                ("db_path".to_string(), db.display().to_string()),
            ]
            .into_iter()
            .collect(),
            ..BridgeConfig::default()
        },
        ..BridgesConfig::default()
    };
    let manager = BridgeManager::from_config(&cfg);
    let messages = manager.poll("imessage").await.unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].id, "imessage-7");
    assert_eq!(messages[0].sender, "+15551234567");
    assert_eq!(messages[0].text, "hello there");
    assert!(messages[0].timestamp.is_some());
    assert_eq!(messages[1].sender, "bob@example.com");
    // The cursor advanced to the newest rowid.
    assert_eq!(manager.imessage().last_rowid(), 8);

    manager.shutdown().await;
}

// ---------------------------------------------------------------------------
// 8. background polling
// ---------------------------------------------------------------------------

#[tokio::test]
async fn start_polling_forwards_inbound_messages() {
    let (mock, base, server) = start_mock().await;
    *mock.telegram_updates.lock().unwrap() = vec![json!({
        "update_id": 900,
        "message": {
            "message_id": 42,
            "chat": { "id": 1234 },
            "from": { "username": "alice" },
            "text": "ping from telegram",
            "date": 1_700_000_000
        }
    })];

    let cfg = BridgesConfig {
        enabled: true,
        telegram: BridgeConfig {
            enabled: true,
            token: Some("poll-token".to_string()),
            options: [
                ("poll_interval_ms".to_string(), "50".to_string()),
                ("default_target".to_string(), "chat-1234".to_string()),
            ]
            .into_iter()
            .collect(),
            ..base_cfg(&base)
        },
        ..BridgesConfig::default()
    };
    let manager = Arc::new(BridgeManager::from_config(&cfg));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let handles = manager.start_polling(tx);
    assert_eq!(handles.len(), 1, "only the configured bridge polls");

    let inbound = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("inbound message within timeout")
        .expect("channel still open");
    assert_eq!(inbound.bridge, "telegram");
    assert_eq!(inbound.sender, "alice");
    assert_eq!(inbound.target, "chat-1234");
    assert_eq!(inbound.text, "ping from telegram");

    for handle in handles {
        handle.abort();
    }
    manager.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn start_polling_survives_poll_errors() {
    // Point the bridge at a port with no listener: the loop must log the error
    // and keep running instead of dying.
    let cfg = BridgesConfig {
        enabled: true,
        discord: BridgeConfig {
            enabled: true,
            token: Some("token".to_string()),
            allow: vec!["chan-1".to_string()],
            options: [("poll_interval_ms".to_string(), "25".to_string())]
                .into_iter()
                .collect(),
            ..base_cfg("http://127.0.0.1:1")
        },
        ..BridgesConfig::default()
    };
    let manager = Arc::new(BridgeManager::from_config(&cfg));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let handles = manager.start_polling(tx);
    assert_eq!(handles.len(), 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!handles[0].is_finished(), "poll loop must survive errors");
    assert!(rx.try_recv().is_err(), "no messages when the poll fails");

    for handle in handles {
        handle.abort();
    }
    manager.shutdown().await;
}

#[tokio::test]
async fn master_switch_off_starts_no_poll_loops() {
    let cfg = BridgesConfig {
        enabled: false,
        discord: BridgeConfig {
            enabled: true,
            token: Some("token".to_string()),
            ..base_cfg("http://127.0.0.1:1")
        },
        ..BridgesConfig::default()
    };
    let manager = Arc::new(BridgeManager::from_config(&cfg));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let handles = manager.start_polling(tx);
    assert!(handles.is_empty());
    // And outbound sends are refused by the master switch.
    let err = manager.send("discord", "chan-1", "hi").await.unwrap_err();
    assert!(err.to_string().contains("disabled"), "{err}");
    manager.shutdown().await;
}
