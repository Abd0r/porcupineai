//! End-to-end tests for [`RuntimeTaskRunner`]: a scheduled task really runs a
//! headless agent turn against a local mock OpenAI-compatible HTTP server, and
//! the run history / persisted store reflect it.

use porcupine_agent::{RuntimeTaskRunner, DEFAULT_TASK_TIMEOUT};
use porcupine_core::{Config, InteractionMode, Model, ModelCost, WireApi};
use porcupine_tools::tasks::{
    NewTask, TaskSchedule, TaskScheduler, TaskStore, STATUS_FAILED, STATUS_OK,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// Minimal OpenAI-compatible mock server
// ---------------------------------------------------------------------------

/// How the mock server answers the next chat-completions request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reply {
    /// A normal assistant message with this text.
    Text(&'static str),
    /// Sleep this long before answering (drives the timeout test).
    Slow(u64),
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        // Body already complete?
        if let Some(head_end) = find_header_end(&buf) {
            let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
            let content_length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= head_end + 4 + content_length {
                break;
            }
        }
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    String::from_utf8_lossy(&buf).to_string()
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn sse_body(text: &str) -> String {
    let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "data: {{\"id\":\"chatcmpl-mock\",\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\
\"delta\":{{\"role\":\"assistant\",\"content\":\"{escaped}\"}},\"finish_reason\":null}}]}}\n\n\
data: {{\"id\":\"chatcmpl-mock\",\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\
\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
data: [DONE]\n\n"
    )
}

async fn write_sse(stream: &mut tokio::net::TcpStream, text: &str) {
    let body = sse_body(text);
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\
connection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

/// Start a local mock model server. Returns `(base_url, hit_counter)`.
async fn start_mock(script: Vec<Reply>) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    tokio::spawn(async move {
        let mut index = 0usize;
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let _ = read_request(&mut stream).await;
            // The runtime also does an initial streaming request per step; a
            // step that is not scripted falls back to a plain refusal text.
            let reply = script
                .get(index)
                .copied()
                .unwrap_or(Reply::Text("unscripted mock reply"));
            index = index.saturating_add(1);
            hits_bg.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                match reply {
                    Reply::Text(text) => write_sse(&mut stream, text).await,
                    Reply::Slow(secs) => {
                        tokio::time::sleep(Duration::from_secs(secs)).await;
                        write_sse(&mut stream, "too late").await;
                    }
                }
            });
        }
    });
    (format!("http://{addr}"), hits)
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn model(provider: &str) -> Model {
    Model {
        id: "mock-model".to_string(),
        name: "Mock Model".to_string(),
        provider: provider.to_string().into(),
        api: WireApi::OpenAiCompletions,
        base_url: String::new(),
        reasoning: false,
        input: vec!["text".to_string()],
        cost: ModelCost::default(),
        context_window: 128_000,
        max_tokens: Some(2048),
        thinking_level_map: serde_json::Value::Null,
        compat: serde_json::Value::Null,
    }
}

fn config(home: &std::path::Path, base_url: &str) -> Config {
    // Seed a credential so `CredentialResolver` finds an API key for the
    // mock provider without touching the real keychain or environment.
    write_auth(home);
    Config {
        home_dir: home.to_path_buf(),
        cwd: home.to_path_buf(),
        base_url: Some(base_url.to_string()),
        mode: InteractionMode::Normal,
        no_session: true,
        max_agent_steps: 2,
        subagent_concurrency: 1,
        request_timeout_secs: 30,
        max_retries: 0,
        ..Config::default()
    }
}

/// Write `<home>/auth.json` with an API key for the `openai` provider.
fn write_auth(home: &std::path::Path) {
    let body = serde_json::json!({
        "api_keys": { "openai": "test-key" }
    });
    std::fs::write(home.join("auth.json"), body.to_string()).expect("write auth.json");
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_task_runs_a_real_turn_and_persists_the_output() {
    let (base_url, hits) = start_mock(vec![Reply::Text("MOCK_ANSWER_42")]).await;
    let home = tempfile::tempdir().expect("temp dir");
    let cfg = config(home.path(), &base_url);
    let model = model("openai");

    let scheduler = TaskScheduler::new(home.path());
    scheduler.set_runner(Arc::new(
        RuntimeTaskRunner::new(cfg.clone(), model.clone()).with_timeout(Duration::from_secs(30)),
    ));

    // A task that was due one second ago: `tick` must fire it exactly once.
    let due = chrono::Utc::now() - chrono::Duration::seconds(1);
    let task = scheduler
        .create(NewTask::new(
            "nightly summary",
            "summarise the repo",
            TaskSchedule::Once { at: due },
        ))
        .expect("create task");

    let fired = scheduler.tick(chrono::Utc::now()).await;
    assert_eq!(fired.len(), 1, "exactly one due task should fire");
    assert_eq!(fired[0].0, task.id);
    let run = &fired[0].1;
    assert_eq!(run.status, STATUS_OK, "run output: {:?}", run.output);
    assert!(
        run.output
            .as_deref()
            .unwrap_or("")
            .contains("MOCK_ANSWER_42"),
        "expected the model text in the run output, got: {:?}",
        run.output
    );
    assert!(hits.load(Ordering::SeqCst) >= 1, "mock server was not hit");

    // The record on the scheduler keeps the run.
    let stored = scheduler.get(&task.id).expect("task still present");
    assert_eq!(stored.runs.len(), 1);
    assert!(stored.last_run().expect("last run").is_ok());
    assert!(stored.last_run_at.is_some());
    // One-shot tasks are retired after firing.
    assert!(!stored.enabled);

    // Persistence: a fresh store over the same directory sees the same run.
    let reloaded = TaskStore::new(home.path()).load().expect("reload store");
    assert_eq!(reloaded.len(), 1);
    assert_eq!(reloaded[0].id, task.id);
    assert_eq!(
        reloaded[0].last_run().expect("persisted run").status,
        STATUS_OK
    );
    assert!(reloaded[0]
        .last_run()
        .expect("persisted run")
        .output
        .as_deref()
        .unwrap_or("")
        .contains("MOCK_ANSWER_42"));

    scheduler.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_now_executes_the_attached_runtime_runner() {
    let (base_url, _hits) = start_mock(vec![Reply::Text("run-now-ok")]).await;
    let home = tempfile::tempdir().expect("temp dir");
    let cfg = config(home.path(), &base_url);

    let scheduler = TaskScheduler::new(home.path());
    scheduler.set_runner(Arc::new(
        RuntimeTaskRunner::new(cfg, model("openai")).with_timeout(Duration::from_secs(30)),
    ));
    let task = scheduler
        .create(NewTask::new(
            "ad hoc",
            "do the thing",
            TaskSchedule::Interval { seconds: 3600 },
        ))
        .expect("create task");

    let run = scheduler.run_now(&task.id).await.expect("run now");
    assert_eq!(run.status, STATUS_OK, "output: {:?}", run.output);
    assert!(run.output.as_deref().unwrap_or("").contains("run-now-ok"));
    assert_eq!(scheduler.get(&task.id).expect("task").runs.len(), 1);
    scheduler.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_provider_aborts_at_the_timeout_and_records_a_failed_run() {
    let (base_url, _hits) = start_mock(vec![Reply::Slow(30)]).await;
    let home = tempfile::tempdir().expect("temp dir");
    let cfg = config(home.path(), &base_url);

    let scheduler = TaskScheduler::new(home.path());
    scheduler.set_runner(Arc::new(
        RuntimeTaskRunner::new(cfg, model("openai")).with_timeout(Duration::from_millis(300)),
    ));
    let task = scheduler
        .create(NewTask::new(
            "slow",
            "take your time",
            TaskSchedule::Interval { seconds: 3600 },
        ))
        .expect("create task");

    let started = std::time::Instant::now();
    let run = scheduler.run_now(&task.id).await.expect("run now");
    assert_eq!(run.status, STATUS_FAILED, "output: {:?}", run.output);
    let output = run.output.as_deref().unwrap_or("");
    assert!(
        output.contains("timed out"),
        "timeout message missing: {output:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the runner must abort instead of waiting for the provider"
    );
    scheduler.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ask_mode_is_downgraded_and_empty_prompts_fail_closed() {
    let (base_url, _hits) = start_mock(vec![Reply::Text("ask-mode-ok")]).await;
    let home = tempfile::tempdir().expect("temp dir");
    // `Ask` would prompt for every mutation; a scheduled run has no human, so
    // the runner downgrades it to `Normal` instead of failing closed.
    let cfg = Config {
        mode: InteractionMode::Ask,
        ..config(home.path(), &base_url)
    };

    let scheduler = TaskScheduler::new(home.path());
    scheduler.set_runner(Arc::new(
        RuntimeTaskRunner::new(cfg.clone(), model("openai")).with_timeout(Duration::from_secs(30)),
    ));
    let task = scheduler
        .create(NewTask::new(
            "unattended",
            "say hello",
            TaskSchedule::Interval { seconds: 3600 },
        ))
        .expect("create task");
    let run = scheduler.run_now(&task.id).await.expect("run now");
    assert_eq!(run.status, STATUS_OK, "output: {:?}", run.output);
    assert!(run.output.as_deref().unwrap_or("").contains("ask-mode-ok"));

    // An empty prompt never reaches the model.
    let empty = scheduler
        .create(NewTask::new(
            "empty",
            "   ",
            TaskSchedule::Interval { seconds: 3600 },
        ))
        .expect("create empty task");
    let run = scheduler.run_now(&empty.id).await.expect("run now");
    assert_eq!(run.status, STATUS_FAILED);
    assert!(
        run.output.as_deref().unwrap_or("").contains("empty prompt"),
        "output: {:?}",
        run.output
    );
    scheduler.shutdown().await;
}

#[test]
fn default_timeout_constant_is_exposed() {
    assert_eq!(DEFAULT_TASK_TIMEOUT, Duration::from_secs(120));
}
