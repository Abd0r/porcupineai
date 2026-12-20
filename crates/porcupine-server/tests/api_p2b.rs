//! Integration tests for the Sprint P2B HTTP/SSE API surface.
//!
//! Every test boots a real axum server on an ephemeral port with a tempfile
//! home directory, a tempfile-backed `SessionStore`, a `TaskScheduler` rooted
//! at the same temp home, and a mock `Provider` (no network, no real home).
//!
//! The endpoints are exercised exactly the way `serve_http_with` wires them,
//! so both the Phase-0 contract (`/api/health`, `/api/session`, `/api/sessions`,
//! `/api/prompt`) and every P2B route are covered.

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use futures_util::StreamExt;
use porcupine_agent::{AgentConfig, AgentDeps, AgentRuntime};
use porcupine_core::{
    CompletionRequest, InteractionMode, Model, ModelCost, Provider, Result, StreamEvent,
    ThinkingLevel, WireApi,
};
use porcupine_sandbox::PolicyEngine;
use porcupine_server::{serve_http_with, AppState, ServerConfig, ServerHandle};
use porcupine_storage::SessionStore;
use porcupine_tools::tasks::TaskScheduler;
use porcupine_tools::ToolRegistry;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// Mock provider + harness
// ---------------------------------------------------------------------------

/// Provider that echoes the last user message, mirroring `tests/http_ws.rs`.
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

fn build_runtime(home: &std::path::Path, store: Arc<SessionStore>) -> Arc<AgentRuntime> {
    let cfg = AgentConfig {
        session_id: "attached-session".to_string(),
        model: mock_model(),
        cwd: home.to_path_buf(),
        system_prompt: None,
        max_tokens: None,
        temperature: None,
        thinking_level: ThinkingLevel::Off,
        mode: InteractionMode::Normal,
        max_steps: 8,
        max_subagent_concurrency: 2,
        auto_compact_threshold: 0.85,
        no_session: false,
        session_title: Some("attached".to_string()),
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
    AgentRuntime::new(cfg, deps).expect("build runtime")
}

/// One running server plus the tempdir that owns its state.
struct Harness {
    _tmp: tempfile::TempDir,
    home: std::path::PathBuf,
    base: String,
    handle: ServerHandle,
    tasks: Arc<TaskScheduler>,
    client: reqwest::Client,
}

impl Harness {
    async fn stop(self) {
        self.handle.stop().await;
        self.tasks.shutdown().await;
    }
}

/// Boot a full P2B server over a tempfile home.
async fn harness() -> Harness {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().to_path_buf();
    // The scheduler stores `tasks.json` under the same (temp) home.
    let tasks = TaskScheduler::start(home.clone());
    let store = Arc::new(SessionStore::open(&home.join("sessions.db")).expect("open store"));
    let runtime = build_runtime(&home, store.clone());
    let cfg = porcupine_core::Config {
        home_dir: home.clone(),
        cwd: home.clone(),
        ..porcupine_core::Config::default()
    };
    let state = AppState::new(runtime, Some(store))
        .with_config(cfg)
        .with_tasks(tasks.clone());
    let handle = serve_http_with(
        ServerConfig {
            bind: "127.0.0.1".to_string(),
            port: 0,
            web_dir: None,
            cors_any: false,
            api_token: None,
        },
        state,
    )
    .await
    .expect("serve");
    Harness {
        base: handle.url(),
        handle,
        tasks,
        home,
        client: reqwest::Client::new(),
        _tmp: tmp,
    }
}

impl Harness {
    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    async fn get_json(&self, path: &str) -> (reqwest::StatusCode, Value) {
        let resp = self.client.get(self.url(path)).send().await.expect("GET");
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        (status, body)
    }

    async fn post_json(&self, path: &str, body: Value) -> (reqwest::StatusCode, Value) {
        let resp = self
            .client
            .post(self.url(path))
            .json(&body)
            .send()
            .await
            .expect("POST");
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        (status, body)
    }

    async fn patch_json(&self, path: &str, body: Value) -> (reqwest::StatusCode, Value) {
        let resp = self
            .client
            .patch(self.url(path))
            .json(&body)
            .send()
            .await
            .expect("PATCH");
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        (status, body)
    }

    async fn delete_json(&self, path: &str) -> (reqwest::StatusCode, Value) {
        let resp = self
            .client
            .delete(self.url(path))
            .send()
            .await
            .expect("DELETE");
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        (status, body)
    }
}

// ---------------------------------------------------------------------------
// Sessions CRUD
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sessions_create_list_get_and_delete() {
    let h = harness().await;

    // create
    let (status, created) = h
        .post_json("/api/sessions", json!({"title": "first"}))
        .await;
    assert_eq!(status, 201, "create: {created}");
    let id = created["session"]["id"].as_str().expect("id").to_string();
    assert_eq!(created["session"]["title"], "first");

    // the store's list route (Phase 0) sees it too
    let (status, listed) = h.get_json("/api/sessions").await;
    assert_eq!(status, 200);
    assert!(listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["id"] == id.as_str()));

    // get (Phase 0 shape: session + messages + plan)
    let (status, got) = h.get_json(&format!("/api/sessions/{id}")).await;
    assert_eq!(status, 200);
    assert_eq!(got["session"]["id"], id.as_str());
    assert!(got["messages"].is_array());
    assert!(got.get("plan").is_some(), "plan key preserved: {got}");

    // unknown id -> 404
    let (status, body) = h.get_json("/api/sessions/nope").await;
    assert_eq!(status, 404);
    assert!(body["error"].is_string());

    // delete then 404 on the second delete
    let (status, ack) = h.delete_json(&format!("/api/sessions/{id}")).await;
    assert_eq!(status, 200);
    assert_eq!(ack["deleted"], true);
    let (status, _) = h.delete_json(&format!("/api/sessions/{id}")).await;
    assert_eq!(status, 404);

    h.stop().await;
}

#[tokio::test]
async fn sessions_create_accepts_an_absent_body() {
    let h = harness().await;
    // No JSON body at all: `title` is optional, so this must still create.
    let resp = h
        .client
        .post(h.url("/api/sessions"))
        .header("content-type", "application/json")
        .body("")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "empty body create");
    let body: Value = resp.json().await.unwrap();
    assert!(body["session"]["id"].is_string(), "create: {body}");
    assert!(body["session"]["title"].is_null(), "title: {body}");

    // An explicit JSON object with no title behaves the same.
    let (status, body) = h.post_json("/api/sessions", json!({})).await;
    assert_eq!(status, 201, "empty object create: {body}");
    assert!(body["session"]["id"].is_string());

    h.stop().await;
}

#[tokio::test]
async fn sessions_fork_accepts_an_absent_body_and_rejects_a_bad_entry() {
    let h = harness().await;
    let (_, created) = h
        .post_json("/api/sessions", json!({"title": "source"}))
        .await;
    let id = created["session"]["id"].as_str().unwrap().to_string();

    // Seed one message so a default (head) fork has something to copy.
    {
        let store = SessionStore::open(&h.home.join("sessions.db")).unwrap();
        store
            .append_message(&id, &porcupine_core::Message::user("root message"))
            .unwrap();
    }

    // No body at all -> fork from the head.
    let resp = h
        .client
        .post(h.url(&format!("/api/sessions/{id}/fork")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "bodyless fork");
    let forked: Value = resp.json().await.unwrap();
    assert!(forked["session"]["id"].is_string());

    // A fork position that does not exist in the session -> 400.
    let (status, body) = h
        .post_json(
            &format!("/api/sessions/{id}/fork"),
            json!({"at_entry_id": 999_999}),
        )
        .await;
    assert_eq!(status, 400, "bad fork position: {body}");
    assert_eq!(body["code"], "fork_failed");

    // Forking an unknown session -> 404.
    let (status, body) = h.post_json("/api/sessions/nope/fork", json!({})).await;
    assert_eq!(status, 404);
    assert_eq!(body["code"], "session_not_found");

    h.stop().await;
}

#[tokio::test]
async fn sessions_rename_and_validation() {
    let h = harness().await;
    let (_, created) = h.post_json("/api/sessions", json!({"title": "old"})).await;
    let id = created["session"]["id"].as_str().unwrap().to_string();

    let (status, body) = h
        .patch_json(&format!("/api/sessions/{id}"), json!({"title": "new"}))
        .await;
    assert_eq!(status, 200, "rename: {body}");
    assert_eq!(body["session"]["title"], "new");

    // empty title -> 400
    let (status, body) = h
        .patch_json(&format!("/api/sessions/{id}"), json!({"title": "   "}))
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["code"], "invalid_title");

    // unknown id -> 404
    let (status, body) = h
        .patch_json("/api/sessions/nope", json!({"title": "x"}))
        .await;
    assert_eq!(status, 404);
    assert_eq!(body["code"], "session_not_found");

    h.stop().await;
}

#[tokio::test]
async fn sessions_fork_clone_tree_and_export() {
    let h = harness().await;

    // Seed a session with a transcript via the mock runtime's store.
    let (_, created) = h.post_json("/api/sessions", json!({"title": "root"})).await;
    let root_id = created["session"]["id"].as_str().unwrap().to_string();
    {
        let store = SessionStore::open(&h.home.join("sessions.db")).unwrap();
        let msg = porcupine_core::Message::user("hello world");
        let assistant = porcupine_core::Message::new(
            porcupine_core::Role::Assistant,
            vec![porcupine_core::ContentBlock::text("hi back")],
        );
        store.append_message(&root_id, &msg).unwrap();
        store.append_message(&root_id, &assistant).unwrap();
    }

    // fork at the default head
    let (status, forked) = h
        .post_json(
            &format!("/api/sessions/{root_id}/fork"),
            json!({"title": "branch"}),
        )
        .await;
    assert_eq!(status, 201, "fork: {forked}");
    let fork_id = forked["session"]["id"].as_str().unwrap().to_string();
    assert_ne!(fork_id, root_id);
    assert_eq!(forked["session"]["parent_session_id"], root_id.as_str());

    // clone
    let (status, cloned) = h
        .post_json(&format!("/api/sessions/{root_id}/clone"), json!({}))
        .await;
    assert_eq!(status, 201, "clone: {cloned}");
    let clone_id = cloned["session"]["id"].as_str().unwrap().to_string();
    assert_ne!(clone_id, root_id);

    // tree rooted at the original session contains all three
    let (status, tree) = h.get_json(&format!("/api/sessions/{root_id}/tree")).await;
    assert_eq!(status, 200);
    let nodes = tree.as_array().expect("tree array");
    let ids: Vec<&str> = nodes
        .iter()
        .map(|n| n["id"].as_str().unwrap_or_default())
        .collect();
    assert!(ids.contains(&root_id.as_str()), "tree: {tree}");
    assert!(ids.contains(&fork_id.as_str()), "tree: {tree}");
    assert!(nodes.iter().all(|n| n["depth"].is_number()));
    assert!(nodes.iter().all(|n| n.get("entry_count").is_some()));

    // export markdown (default)
    let resp = h
        .client
        .get(h.url(&format!("/api/sessions/{root_id}/export")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let ctype = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        ctype.starts_with("text/markdown"),
        "unexpected content-type {ctype}"
    );
    let md = resp.text().await.unwrap();
    assert!(md.contains("hello world"), "markdown export: {md}");

    // export json
    let resp = h
        .client
        .get(h.url(&format!("/api/sessions/{root_id}/export?format=json")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let ctype = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(ctype.starts_with("application/json"), "ctype {ctype}");
    let doc: Value = resp.json().await.unwrap();
    assert_eq!(doc["session"]["id"], root_id.as_str());
    assert!(doc["entries"].is_array());

    // unknown format -> 400
    let (status, body) = h
        .get_json(&format!("/api/sessions/{root_id}/export?format=xml"))
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["code"], "invalid_format");

    // export unknown session -> 404
    let (status, _) = h.get_json("/api/sessions/nope/export?format=json").await;
    assert_eq!(status, 404);

    h.stop().await;
}

// ---------------------------------------------------------------------------
// Turns / SSE
// ---------------------------------------------------------------------------

/// Read SSE frames from an HTTP response, returning `(event, data)` pairs.
async fn collect_sse(resp: reqwest::Response) -> Vec<(String, String)> {
    let mut frames: Vec<(String, String)> = Vec::new();
    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.expect("chunk");
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(idx) = buf.find("\n\n") {
            let frame = buf[..idx].to_string();
            buf = buf[idx + 2..].to_string();
            let mut event = String::new();
            let mut data = String::new();
            for line in frame.lines() {
                if let Some(rest) = line.strip_prefix("event:") {
                    event = rest.trim().to_string();
                } else if let Some(rest) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(rest.trim());
                }
            }
            if !event.is_empty() || !data.is_empty() {
                frames.push((event.clone(), data));
            }
            if event == "done" {
                return frames;
            }
        }
    }
    frames
}

#[tokio::test]
async fn attached_session_messages_stream_sse_with_done_frame() {
    let h = harness().await;
    let resp = h
        .client
        .post(h.url("/api/sessions/attached-session/messages"))
        .json(&json!({"text": "hello stream"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let ctype = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(ctype.starts_with("text/event-stream"), "ctype {ctype}");

    let frames = tokio::time::timeout(Duration::from_secs(20), collect_sse(resp))
        .await
        .expect("stream timed out");
    assert!(!frames.is_empty(), "no SSE frames");
    // at least one agent event carrying the streamed delta
    let agent_frames: Vec<&(String, String)> =
        frames.iter().filter(|(e, _)| e == "agent").collect();
    assert!(!agent_frames.is_empty(), "no agent frames: {frames:?}");
    assert!(
        agent_frames.iter().any(|(_, d)| d.contains("hello stream")),
        "streamed delta missing: {agent_frames:?}"
    );
    // final done frame
    let (event, data) = frames.last().unwrap();
    assert_eq!(event, "done");
    let done: Value = serde_json::from_str(data).unwrap();
    assert_eq!(done["status"], "ok", "done frame: {done}");
    assert_eq!(done["text"], "echo(0): hello stream");
    assert_eq!(done["session_id"], "attached-session");

    h.stop().await;
}

#[tokio::test]
async fn messages_rejects_empty_text_and_unknown_session() {
    let h = harness().await;

    // empty text -> 400
    let resp = h
        .client
        .post(h.url("/api/sessions/attached-session/messages"))
        .json(&json!({"text": "  "}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["code"], "invalid_message");

    // unknown session (not attached, not in store) -> 404
    let resp = h
        .client
        .post(h.url("/api/sessions/does-not-exist/messages"))
        .json(&json!({"text": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["code"], "session_not_found");

    h.stop().await;
}

#[tokio::test]
async fn abort_returns_202_and_compact_requires_attached() {
    let h = harness().await;

    let resp = h
        .client
        .post(h.url("/api/sessions/attached-session/abort"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 202);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "aborting");

    // abort for a non-attached session is a conflict
    let (status, body) = h.post_json("/api/sessions/other/abort", json!({})).await;
    assert_eq!(status, 409);
    assert_eq!(body["code"], "session_not_attached");

    // compact on the attached session returns the outcome fields
    let (status, body) = h
        .post_json("/api/sessions/attached-session/compact", json!({}))
        .await;
    assert_eq!(status, 200, "compact: {body}");
    assert!(body["tokens_before"].is_number());
    assert!(body["tokens_after"].is_number());
    assert!(body["pruned_entries"].is_number());
    assert!(body["strong"].is_boolean());

    // compact for a non-attached session is a conflict
    let (status, body) = h.post_json("/api/sessions/other/compact", json!({})).await;
    assert_eq!(status, 409);
    assert_eq!(body["code"], "session_not_attached");

    h.stop().await;
}

// ---------------------------------------------------------------------------
// Models / settings / providers
// ---------------------------------------------------------------------------

#[tokio::test]
async fn models_list_and_refresh_are_structured() {
    let h = harness().await;

    let (status, body) = h.get_json("/api/models").await;
    assert_eq!(status, 200);
    assert!(body["count"].is_number());
    let models = body["models"].as_array().expect("models array");
    assert_eq!(body["count"].as_u64().unwrap() as usize, models.len());
    for m in models {
        assert!(m["id"].is_string());
        assert!(m["provider"].is_string());
        assert!(m["context_window"].is_number());
        assert!(m.get("name").is_some());
    }

    // `POST /api/models/refresh` hits models.dev. Tests must stay offline: the
    // endpoint is allowed to fail, but it must fail *structured* (or succeed
    // structured). It must never hang or panic.
    let resp = tokio::time::timeout(
        Duration::from_secs(60),
        h.client
            .post(h.url("/api/models/refresh"))
            .json(&json!({}))
            .send(),
    )
    .await
    .expect("refresh request timed out")
    .expect("refresh request");
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if status.is_success() {
        assert!(body["refreshed"].is_number(), "refresh body: {body}");
        assert!(body["count"].is_number(), "refresh body: {body}");
    } else {
        assert!(status.is_server_error(), "unexpected status {status}");
        assert!(body["error"].is_string(), "error body: {body}");
        assert_eq!(body["code"], "catalog_refresh_failed");
    }

    h.stop().await;
}

#[tokio::test]
async fn settings_get_patch_persist_and_validate() {
    let h = harness().await;

    let (status, settings) = h.get_json("/api/settings").await;
    assert_eq!(status, 200);
    assert!(settings["hud_mode"].is_string(), "settings: {settings}");

    let (status, updated) = h
        .patch_json(
            "/api/settings",
            json!({
                "theme": "solarized",
                "hud_mode": "compact",
                "mode": "auto",
                "thinking_level": "high",
                "sandbox": true,
                "collapse_thinking": false,
                "scoped_models": ["mock/mock-1"],
                "default_provider": "mock",
                "default_model": "mock-1",
                "temperature": 0.5,
                "max_tokens": 2048,
                "unknown_field_is_ignored": 42
            }),
        )
        .await;
    assert_eq!(status, 200, "patch: {updated}");
    assert_eq!(updated["theme"], "solarized");
    assert_eq!(updated["hud_mode"], "compact");
    assert_eq!(updated["mode"], "auto");
    assert_eq!(updated["thinking_level"], "high");
    assert_eq!(updated["sandbox"], true);
    assert_eq!(updated["collapse_thinking"], false);
    assert_eq!(updated["scoped_models"].as_array().unwrap().len(), 1);
    assert_eq!(updated["default_provider"], "mock");
    assert_eq!(updated["default_model"], "mock-1");
    assert!(updated.get("unknown_field_is_ignored").is_none());

    // persisted to settings.json on disk and reflected by a fresh GET
    let path = h.home.join("settings.json");
    let raw = std::fs::read_to_string(&path).expect("settings.json written");
    assert!(raw.contains("solarized"), "persisted settings: {raw}");
    let (status, reloaded) = h.get_json("/api/settings").await;
    assert_eq!(status, 200);
    assert_eq!(reloaded["theme"], "solarized");
    assert_eq!(reloaded["hud_mode"], "compact");

    // malformed values -> 400
    let (status, body) = h.patch_json("/api/settings", json!({"hud_mode": 7})).await;
    assert_eq!(status, 400);
    assert_eq!(body["code"], "invalid_settings");

    let (status, body) = h
        .patch_json("/api/settings", json!({"thinking_level": "nope"}))
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["code"], "invalid_settings");

    let (status, body) = h
        .patch_json("/api/settings", json!({"temperature": 9.0}))
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["code"], "invalid_settings");

    // a non-object body is rejected
    let resp = h
        .client
        .patch(h.url("/api/settings"))
        .json(&json!([1, 2, 3]))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);

    h.stop().await;
}

#[tokio::test]
async fn providers_lists_statuses_without_leaking_secrets() {
    let h = harness().await;
    const FAKE_KEY: &str = "sk-test-secret-should-never-appear-1234567890";

    // Seed the temp home's auth store with a fake API key.
    {
        let mut store = porcupine_auth::AuthStore::load_at(&h.home.join("auth.json"))
            .unwrap_or_else(|_| porcupine_auth::AuthStore::new_empty());
        store.set_path(h.home.join("auth.json"));
        store.set_api_key("openai", FAKE_KEY).unwrap();
        store.save().unwrap();
    }

    let resp = h.client.get(h.url("/api/providers")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let raw = resp.text().await.unwrap();
    assert!(
        !raw.contains(FAKE_KEY),
        "provider status must never include the key: {raw}"
    );
    let body: Value = serde_json::from_str(&raw).unwrap();
    let rows = body["providers"].as_array().expect("providers array");
    assert!(!rows.is_empty(), "no providers listed: {body}");

    let openai = rows
        .iter()
        .find(|r| r["provider"] == "openai")
        .expect("openai row present");
    assert_eq!(openai["configured"], true, "openai not marked configured");
    assert!(openai["source"].is_string());
    assert!(openai["supports_oauth"].is_boolean());
    assert!(openai["display_name"].is_string());
    assert!(openai.get("env_var").is_some());

    // every row must be secret-free and fully shaped
    for row in rows {
        assert!(row["provider"].is_string());
        assert!(row["configured"].is_boolean());
        assert!(row["source"].is_string());
        assert!(!row.to_string().contains(FAKE_KEY));
    }

    h.stop().await;
}

// ---------------------------------------------------------------------------
// Memory / projects / tasks / MCP / skills
// ---------------------------------------------------------------------------

#[tokio::test]
async fn memory_get_post_and_validation() {
    let h = harness().await;

    let (status, body) = h.get_json("/api/memory").await;
    assert_eq!(status, 200);
    assert!(body["user"].is_string(), "memory: {body}");
    assert!(body["memory"].is_string(), "memory: {body}");
    assert_eq!(body["entries"]["user"], 0);
    assert_eq!(body["entries"]["memory"], 0);

    // append to the default target (memory)
    let (status, body) = h
        .post_json(
            "/api/memory",
            json!({"action": "append", "content": "remember the milk"}),
        )
        .await;
    assert_eq!(status, 200, "append: {body}");
    assert_eq!(body["ok"], true);
    assert!(body["message"].is_string());
    assert!(body["memory"]
        .as_str()
        .unwrap()
        .contains("remember the milk"));
    assert_eq!(body["entries"]["memory"], 1);
    assert_eq!(body["target"], "memory");

    // append to the user profile
    let (status, body) = h
        .post_json(
            "/api/memory",
            json!({"target": "user", "action": "append", "content": "prefers vim"}),
        )
        .await;
    assert_eq!(status, 200, "append user: {body}");
    assert!(body["user"].as_str().unwrap().contains("prefers vim"));

    // replace
    let (status, body) = h
        .post_json(
            "/api/memory",
            json!({
                "action": "replace",
                "old_text": "remember the milk",
                "new_text": "remember the eggs"
            }),
        )
        .await;
    assert_eq!(status, 200, "replace: {body}");
    assert!(body["memory"]
        .as_str()
        .unwrap()
        .contains("remember the eggs"));

    // clear
    let (status, body) = h.post_json("/api/memory", json!({"action": "clear"})).await;
    assert_eq!(status, 200, "clear: {body}");
    assert_eq!(body["entries"]["memory"], 0);

    // validation: unknown action / target / missing payload
    let (status, body) = h
        .post_json("/api/memory", json!({"action": "frobnicate"}))
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["code"], "invalid_memory_action");

    let (status, body) = h
        .post_json(
            "/api/memory",
            json!({"target": "nope", "action": "append", "content": "x"}),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["code"], "invalid_memory_target");

    let (status, body) = h
        .post_json("/api/memory", json!({"action": "append"}))
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["code"], "invalid_memory_action");

    let (status, _body) = h
        .post_json("/api/memory", json!({"action": "replace"}))
        .await;
    assert_eq!(status, 400);

    h.stop().await;
}

#[tokio::test]
async fn projects_list_add_and_remove() {
    let h = harness().await;

    let (status, body) = h.get_json("/api/projects").await;
    assert_eq!(status, 200);
    assert_eq!(body.as_array().unwrap().len(), 0);

    // add a real directory so canonicalization succeeds deterministically
    let project_dir = h.home.join("my-project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (status, created) = h
        .post_json(
            "/api/projects",
            json!({
                "path": project_dir.to_string_lossy(),
                "name": "my-project",
                "description": "a test project"
            }),
        )
        .await;
    assert_eq!(status, 201, "add project: {created}");
    assert_eq!(created["created"], true);
    assert_eq!(created["record"]["name"], "my-project");
    assert_eq!(created["record"]["description"], "a test project");

    let (status, listed) = h.get_json("/api/projects").await;
    assert_eq!(status, 200);
    let arr = listed.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "my-project");

    // re-adding by path refreshes rather than duplicates
    let (status, again) = h
        .post_json(
            "/api/projects",
            json!({"path": project_dir.to_string_lossy(), "name": "my-project"}),
        )
        .await;
    assert_eq!(status, 201);
    assert_eq!(again["created"], false);
    let (_, listed) = h.get_json("/api/projects").await;
    assert_eq!(listed.as_array().unwrap().len(), 1);

    // validation: empty path
    let (status, body) = h.post_json("/api/projects", json!({"path": ""})).await;
    assert_eq!(status, 400);
    assert_eq!(body["code"], "invalid_project");

    // remove by name
    let (status, body) = h.delete_json("/api/projects/my-project").await;
    assert_eq!(status, 200);
    assert_eq!(body["removed"], true);

    // removing again reports false (not an error)
    let (status, body) = h.delete_json("/api/projects/my-project").await;
    assert_eq!(status, 200);
    assert_eq!(body["removed"], false);

    h.stop().await;
}

#[tokio::test]
async fn tasks_crud_run_and_validation() {
    let h = harness().await;

    let (status, body) = h.get_json("/api/tasks").await;
    assert_eq!(status, 200);
    assert_eq!(body.as_array().unwrap().len(), 0);

    // create an interval task
    let (status, created) = h
        .post_json(
            "/api/tasks",
            json!({
                "title": "ping",
                "prompt": "say hi",
                "schedule": {"kind": "interval", "seconds": 60}
            }),
        )
        .await;
    assert_eq!(status, 201, "create task: {created}");
    let id = created["id"].as_str().expect("task id").to_string();
    assert_eq!(created["title"], "ping");
    assert_eq!(created["enabled"], true);

    let (status, listed) = h.get_json("/api/tasks").await;
    assert_eq!(status, 200);
    assert_eq!(listed.as_array().unwrap().len(), 1);

    // run now: the default runner is the NoopTaskRunner, so the run is
    // recorded as failed, but the endpoint still returns the TaskRun shape.
    let (status, run) = h
        .post_json(&format!("/api/tasks/{id}/run"), json!({}))
        .await;
    assert_eq!(status, 200, "run task: {run}");
    assert!(run["at"].is_string(), "run: {run}");
    assert!(run["status"].is_string(), "run: {run}");

    // unknown task id -> 404
    let (status, body) = h.post_json("/api/tasks/task-nope/run", json!({})).await;
    assert_eq!(status, 404);
    assert_eq!(body["code"], "task_not_found");

    // bad schedule -> 400 with a structured code
    let (status, body) = h
        .post_json(
            "/api/tasks",
            json!({"title": "bad", "prompt": "x", "schedule": {"kind": "nonsense"}}),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["code"], "invalid_schedule");

    // missing schedule -> 400 (serde rejects the body)
    let resp = h
        .client
        .post(h.url("/api/tasks"))
        .json(&json!({"title": "no schedule", "prompt": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);

    // zero interval -> 400 invalid_task
    let (status, body) = h
        .post_json(
            "/api/tasks",
            json!({
                "title": "zero",
                "prompt": "x",
                "schedule": {"kind": "interval", "seconds": 0}
            }),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["code"], "invalid_task");

    // empty title -> 400 invalid_task
    let (status, body) = h
        .post_json(
            "/api/tasks",
            json!({
                "title": "   ",
                "prompt": "x",
                "schedule": {"kind": "interval", "seconds": 5}
            }),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["code"], "invalid_task");

    // cancel
    let (status, body) = h.delete_json(&format!("/api/tasks/{id}")).await;
    assert_eq!(status, 200);
    assert_eq!(body["cancelled"], true);

    // cancelling an unknown id reports false
    let (status, body) = h.delete_json("/api/tasks/task-nope").await;
    assert_eq!(status, 200);
    assert_eq!(body["cancelled"], false);

    h.stop().await;
}

#[tokio::test]
async fn tasks_endpoints_report_unavailable_without_a_scheduler() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().to_path_buf();
    let store = Arc::new(SessionStore::open(&home.join("sessions.db")).unwrap());
    let runtime = build_runtime(&home, store.clone());
    let cfg = porcupine_core::Config {
        home_dir: home.clone(),
        cwd: home.clone(),
        ..porcupine_core::Config::default()
    };
    let state = AppState::new(runtime, Some(store)).with_config(cfg);
    let handle = serve_http_with(
        ServerConfig {
            bind: "127.0.0.1".to_string(),
            port: 0,
            web_dir: None,
            cors_any: false,
            api_token: None,
        },
        state,
    )
    .await
    .unwrap();
    let base = handle.url();
    let client = reqwest::Client::new();

    for (method, path) in [
        ("GET", "/api/tasks"),
        ("POST", "/api/tasks"),
        ("DELETE", "/api/tasks/task-1"),
        ("POST", "/api/tasks/task-1/run"),
    ] {
        let resp = match method {
            "GET" => client.get(format!("{base}{path}")).send().await.unwrap(),
            "POST" => client
                .post(format!("{base}{path}"))
                .json(&json!({
                    "title": "probe",
                    "prompt": "x",
                    "schedule": {"kind": "interval", "seconds": 5}
                }))
                .send()
                .await
                .unwrap(),
            _ => client.delete(format!("{base}{path}")).send().await.unwrap(),
        };
        assert_eq!(resp.status(), 503, "{method} {path}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["code"], "tasks_unavailable", "{method} {path}");
    }

    handle.stop().await;
}

#[tokio::test]
async fn mcp_status_and_reload_without_a_manager() {
    let h = harness().await;

    let (status, body) = h.get_json("/api/mcp/status").await;
    assert_eq!(status, 200);
    assert_eq!(body["servers"].as_array().unwrap().len(), 0);

    let (status, body) = h.post_json("/api/mcp/reload", json!({})).await;
    assert_eq!(status, 200);
    assert_eq!(body["registered"], 0);
    assert_eq!(body["servers"].as_array().unwrap().len(), 0);

    h.stop().await;
}

/// Mock MCP server (JSON-RPC over plain HTTP) so the MCP status/reload routes
/// are exercised against a real connection, not a stub.
#[derive(Clone)]
struct MockMcp;

async fn mcp_json(State(_): State<MockMcp>, Json(req): Json<Value>) -> Json<Value> {
    let id = req.get("id").cloned().unwrap_or(json!(1));
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let result = match method {
        "initialize" => json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "p2b-mock", "version": "0"}
        }),
        "tools/list" => json!({
            "tools": [{"name": "echo", "description": "echo", "inputSchema": {"type": "object"}}]
        }),
        _ => json!({}),
    };
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

#[tokio::test]
async fn mcp_status_and_reload_with_a_connected_server() {
    let app = Router::new()
        .route("/mcp", post(mcp_json))
        .with_state(MockMcp);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mcp_server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().to_path_buf();
    let store = Arc::new(SessionStore::open(&home.join("sessions.db")).unwrap());
    let runtime = build_runtime(&home, store.clone());
    let cfg = porcupine_core::Config {
        home_dir: home.clone(),
        cwd: home.clone(),
        mcp_servers: vec![porcupine_core::McpServerConfig {
            name: "mock".to_string(),
            transport: porcupine_core::McpServerTransport::Http {
                url: format!("http://{addr}/mcp"),
                headers: std::collections::BTreeMap::new(),
            },
            enabled: true,
            allowed_tools: Vec::new(),
        }],
        ..porcupine_core::Config::default()
    };
    let manager = porcupine_server::mcp::McpManager::connect_all(&cfg).await;
    let state = AppState::new(runtime, Some(store))
        .with_config(cfg)
        .with_mcp(Arc::new(tokio::sync::Mutex::new(manager)));
    let handle = serve_http_with(
        ServerConfig {
            bind: "127.0.0.1".to_string(),
            port: 0,
            web_dir: None,
            cors_any: false,
            api_token: None,
        },
        state,
    )
    .await
    .unwrap();
    let base = handle.url();
    let client = reqwest::Client::new();

    let (status, body) = {
        let resp = client
            .get(format!("{base}/api/mcp/status"))
            .send()
            .await
            .unwrap();
        (resp.status(), resp.json::<Value>().await.unwrap())
    };
    assert_eq!(status, 200, "mcp status: {body}");
    let servers = body["servers"].as_array().unwrap();
    assert_eq!(servers.len(), 1, "status: {body}");
    assert_eq!(servers[0]["name"], "mock");
    assert_eq!(servers[0]["connected"], true);
    assert_eq!(servers[0]["enabled"], true);
    assert_eq!(servers[0]["tool_count"], 1);
    assert_eq!(servers[0]["tools"][0], "mcp_mock_echo");

    let resp = client
        .post(format!("{base}/api/mcp/reload"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert!(body["registered"].as_u64().unwrap() >= 1, "reload: {body}");
    assert_eq!(body["servers"].as_array().unwrap().len(), 1);

    handle.stop().await;
    mcp_server.abort();
}

#[tokio::test]
async fn skills_lists_loaded_skills() {
    let h = harness().await;

    let (status, body) = h.get_json("/api/skills").await;
    assert_eq!(status, 200, "skills: {body}");
    let skills = body["skills"].as_array().expect("skills array");
    // The temp home has no skills dir, so this is at least a well-formed list;
    // seed one below to prove shapes.
    assert_eq!(body["count"].as_u64().unwrap() as usize, skills.len());
    for s in skills {
        assert!(s["name"].is_string());
        assert!(s["description"].is_string());
        assert!(s["path"].is_string());
        assert!(s["origin_label"].is_string());
    }

    h.stop().await;
}

#[tokio::test]
async fn skills_reports_a_discovered_skill_with_its_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().to_path_buf();
    let skill_dir = home.join("skills").join("my-skill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: my-skill\ndescription: does useful things\n---\n\nBody text.\n",
    )
    .unwrap();

    let store = Arc::new(SessionStore::open(&home.join("sessions.db")).unwrap());
    let runtime = build_runtime(&home, store.clone());
    let cfg = porcupine_core::Config {
        home_dir: home.clone(),
        cwd: home.clone(),
        ..porcupine_core::Config::default()
    };
    // Reload resources so the freshly written skill is picked up.
    runtime.reload_resources(&cfg);
    let state = AppState::new(runtime, Some(store)).with_config(cfg);
    let handle = serve_http_with(
        ServerConfig {
            bind: "127.0.0.1".to_string(),
            port: 0,
            web_dir: None,
            cors_any: false,
            api_token: None,
        },
        state,
    )
    .await
    .unwrap();
    let base = handle.url();
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/api/skills"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    let skills = body["skills"].as_array().unwrap();
    let found = skills
        .iter()
        .find(|s| s["name"] == "my-skill")
        .unwrap_or_else(|| panic!("my-skill not listed: {body}"));
    assert_eq!(found["description"], "does useful things");
    assert!(found["path"].as_str().unwrap().ends_with("SKILL.md"));
    // The skill lives in the global skills dir under the home, so the loader
    // labels it `global` (workspace skills report `workspace`).
    assert_eq!(found["origin_label"], "global");

    handle.stop().await;
}

// ---------------------------------------------------------------------------
// Phase-0 contract regression: `/api/health` shape is untouched
// ---------------------------------------------------------------------------

#[tokio::test]
async fn health_keeps_its_phase0_shape() {
    let h = harness().await;
    let (status, body) = h.get_json("/api/health").await;
    assert_eq!(status, 200);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["name"], "porcupine-rs");
    assert!(body["version"].is_string());
    assert_eq!(body["model"], "mock/mock-1");
    assert_eq!(body["session_id"], "attached-session");
    assert_eq!(body["provider"], "mock");

    // `/api/session`, `/api/plan`, `/api/subagents` still answer
    let (status, session) = h.get_json("/api/session").await;
    assert_eq!(status, 200);
    assert_eq!(session["id"], "attached-session");
    let (status, plan) = h.get_json("/api/plan").await;
    assert_eq!(status, 200);
    assert!(plan.get("plan").is_some());
    let (status, subagents) = h.get_json("/api/subagents").await;
    assert_eq!(status, 200);
    assert!(subagents.get("subagents").is_some());

    // Phase-0 queued prompt path still works
    let (status, body) = h
        .post_json("/api/prompt", json!({"prompt": "hello", "wait": true}))
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["status"], "completed");

    h.stop().await;
}
