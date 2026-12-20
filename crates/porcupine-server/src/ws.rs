//! Live WebSocket protocol for the Porcupine cockpit (`/api/ws`, legacy `/ws`).
//!
//! # Server → client frames
//!
//! | frame | shape |
//! |-------|-------|
//! | `snapshot` | `{"type":"snapshot","session_id","model","plan","usage","cost_usd","subagents","mode"}` — always the first frame, re-sent on `snapshot` commands |
//! | event | every [`AgentEvent`] serialized as JSON, tagged by `type` (`turn_started`, `stream`, `message`, `tool_started`, `tool_finished`, `plan_updated`, `subagent_updated`, `subagents_updated`, `usage_updated`, `compaction`, `turn_finished`, `error`, `cancelled`, `info`) |
//! | `ask_question` | `{"type":"ask_question","id","question","options","allow_free_text"}` — broadcast from [`QuestionBroker`] |
//! | `lagged` | `{"type":"lagged","skipped":n}` — the client fell behind the event bus |
//! | `pong` | `{"type":"pong"}` |
//! | acks | `{"type":"mode","mode"}`, `{"type":"model","model","provider"}`, `{"type":"theme","name"}`, `{"type":"abort","ok":true}`, `{"type":"prompt","ok":true}` |
//! | `ask_answered` | `{"type":"ask_answered","id","ok"}` |
//! | `error` | `{"type":"error","message"}` |
//!
//! # Client → server commands
//!
//! `prompt {text|prompt}`, `cancel`, `abort`, `ping`, `snapshot`,
//! `mode {value?}`, `model {provider?, model}`, `theme {name}`,
//! `ask_answer {id, answer?}`.

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::IntoResponse;
use futures_util::{SinkExt, StreamExt};
use porcupine_core::InteractionMode;
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;

use crate::http::AppState;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{broadcast, oneshot};

/// Longest accepted `theme` name (characters).
const MAX_THEME_NAME_LEN: usize = 64;
/// Default theme when no preference was persisted.
const DEFAULT_THEME: &str = "ember-neon";

/// A question prompt forwarded to connected WebSocket clients (`ask_question`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct WsQuestion {
    pub id: String,
    pub question: String,
    pub options: Vec<String>,
    pub allow_free_text: bool,
}

/// Bridges the `ask_question` tool to connected WebSocket clients: prompts are
/// broadcast to every client and the first `ask_answer { id, answer }` command
/// resolves the pending question.
#[derive(Clone)]
pub struct QuestionBroker {
    inner: Arc<QuestionBrokerInner>,
}

struct QuestionBrokerInner {
    tx: broadcast::Sender<WsQuestion>,
    pending: StdMutex<HashMap<String, oneshot::Sender<String>>>,
}

impl Default for QuestionBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl QuestionBroker {
    /// Create an empty broker (no clients connected yet).
    pub fn new() -> Self {
        let (tx, _rx) = broadcast::channel(64);
        Self {
            inner: Arc::new(QuestionBrokerInner {
                tx,
                pending: StdMutex::new(HashMap::new()),
            }),
        }
    }

    /// Broadcast a question to all connected WS clients and wait for the first
    /// answer (bounded timeout). Returns `None` when cancelled or timed out.
    pub async fn ask(
        &self,
        question: String,
        options: Vec<String>,
        allow_free_text: bool,
    ) -> Option<String> {
        let id = uuid::Uuid::new_v4().to_string();
        let (reply_tx, reply_rx) = oneshot::channel();
        {
            let mut pending = self.inner.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.insert(id.clone(), reply_tx);
        }
        let prompt = WsQuestion {
            id: id.clone(),
            question,
            options,
            allow_free_text,
        };
        let _ = self.inner.tx.send(prompt);
        match tokio::time::timeout(Duration::from_secs(300), reply_rx).await {
            Ok(Ok(answer)) if !answer.trim().is_empty() => Some(answer),
            _ => {
                let mut pending = self.inner.pending.lock().unwrap_or_else(|e| e.into_inner());
                pending.remove(&id);
                None
            }
        }
    }

    /// Resolve a pending question from a client's `ask_answer` command.
    /// An empty (or whitespace-only) answer cancels the prompt.
    pub fn answer(&self, id: &str, answer: String) -> bool {
        let tx = {
            let mut pending = self.inner.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.remove(id)
        };
        match tx {
            Some(tx) => tx.send(answer).is_ok(),
            None => false,
        }
    }

    /// Subscribe to question prompts (WS handlers forward them to clients).
    pub fn subscribe(&self) -> broadcast::Receiver<WsQuestion> {
        self.inner.tx.subscribe()
    }

    /// Number of unanswered prompts currently pending.
    pub fn pending_count(&self) -> usize {
        self.inner
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

/// Snapshot payload sent to a WebSocket client on connect (and on `snapshot`).
///
/// Legacy keys (`type`, `session_id`, `model`, `plan`, `usage`, `cost_usd`,
/// `subagents`) are frozen; P2B additions (`mode`, `theme`) are additive.
pub(crate) fn snapshot_json(
    runtime: &porcupine_agent::AgentRuntime,
    mode: InteractionMode,
    theme: Option<&str>,
) -> Value {
    let model = runtime.model();
    let thinking_level = runtime.config_snapshot().thinking_level;
    let supported_thinking_levels: Vec<&str> = model
        .supported_thinking_levels()
        .into_iter()
        .map(|l| l.as_str())
        .collect();
    json!({
        "type": "snapshot",
        "session_id": runtime.session_id(),
        "model": model.full_ref(),
        "plan": runtime.plan(),
        "usage": runtime.usage(),
        "context_tokens": runtime.last_prompt_tokens(),
        "cost_usd": runtime.cost_usd(),
        "subagents": runtime.subagents(),
        "mode": mode.label().to_ascii_lowercase(),
        "theme": theme.unwrap_or(DEFAULT_THEME),
        "thinking_level": thinking_level.as_str(),
        "supported_thinking_levels": supported_thinking_levels,
    })
}

/// True when an HTTP `Origin` header is absent (native CLI / `attach` client)
/// or points strictly at a loopback host (`localhost`, `127.0.0.1`, `[::1]`).
fn is_allowed_ws_origin(origin: Option<&str>) -> bool {
    let Some(raw) = origin.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let rest = raw
        .strip_prefix("http://")
        .or_else(|| raw.strip_prefix("https://"))
        .unwrap_or("");
    let host_port = rest.split('/').next().unwrap_or("");
    let host = if host_port.starts_with('[') {
        host_port
            .split(']')
            .next()
            .map(|h| format!("{h}]"))
            .unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or("").to_string()
    };
    matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "[::1]"
    )
}

/// Axum upgrade handler for `GET /api/ws` and legacy `GET /ws`.
pub async fn ws_api_handler(
    ws: WebSocketUpgrade,
    headers: axum::http::HeaderMap,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let origin = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok());
    if !is_allowed_ws_origin(origin) {
        return (
            axum::http::StatusCode::FORBIDDEN,
            "forbidden cross-origin websocket upgrade",
        )
            .into_response();
    }
    ws.on_upgrade(move |socket| handle_ws(socket, state))
        .into_response()
}

/// Send `value` as a text frame; `Err(())` means the socket is gone.
async fn send_json(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    value: &Value,
) -> std::result::Result<(), ()> {
    let text = value.to_string();
    sender
        .send(Message::Text(text.into()))
        .await
        .map_err(|_| ())
}

async fn send_error(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    message: impl Into<String>,
) -> std::result::Result<(), ()> {
    send_json(sender, &json!({"type": "error", "message": message.into()})).await
}

/// Read a string field, trimmed, if present and non-empty.
fn str_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = value.get(*key).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

/// Best-effort persistence of the selected interaction mode to
/// `$PORCUPINE_RS_HOME/settings.json`. Failures are logged, never fatal.
fn persist_mode(home_dir: &std::path::Path, mode: InteractionMode) {
    match porcupine_core::Config::load(home_dir) {
        Ok(mut cfg) => {
            cfg.mode = mode;
            if let Err(e) = cfg.save() {
                tracing::debug!("ws: could not persist mode to settings.json: {e}");
            }
        }
        Err(e) => tracing::debug!("ws: could not load settings.json to persist mode: {e}"),
    }
}

/// Best-effort persistence of the selected theme name.
fn persist_theme(home_dir: &std::path::Path, theme: &str) {
    match porcupine_core::Config::load(home_dir) {
        Ok(mut cfg) => {
            cfg.theme = Some(theme.to_string());
            if let Err(e) = cfg.save() {
                tracing::debug!("ws: could not persist theme to settings.json: {e}");
            }
        }
        Err(e) => tracing::debug!("ws: could not load settings.json to persist theme: {e}"),
    }
}

async fn handle_ws(socket: WebSocket, state: AppState) {
    let (mut sender, mut receiver) = socket.split();

    // First frame is always the snapshot (legacy contract).
    let home_dir = state.config.home_dir.clone();
    let initial_mode = state.runtime.config_snapshot().mode;
    let initial_theme = state.config.theme.clone();
    let snapshot = snapshot_json(&state.runtime, initial_mode, initial_theme.as_deref());
    if send_json(&mut sender, &snapshot).await.is_err() {
        return;
    }

    let mut rx = state.runtime.subscribe();
    let mut questions = state.questions.subscribe();
    let mut turn_task: Option<tokio::task::JoinHandle<()>> = None;

    loop {
        tokio::select! {
            ev = rx.recv() => {
                match ev {
                    Ok(ev) => {
                        if let Ok(text) = serde_json::to_string(&ev) {
                            if sender.send(Message::Text(text.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        let frame = json!({"type": "lagged", "skipped": skipped});
                        if send_json(&mut sender, &frame).await.is_err() {
                            break;
                        }
                    }
                    Err(RecvError::Closed) => break,
                }
            }
            question = questions.recv() => {
                match question {
                    Ok(question) => {
                        let frame = json!({
                            "type": "ask_question",
                            "id": question.id,
                            "question": question.question,
                            "options": question.options,
                            "allow_free_text": question.allow_free_text,
                        });
                        if send_json(&mut sender, &frame).await.is_err() {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        let frame = json!({"type": "lagged", "skipped": skipped});
                        if send_json(&mut sender, &frame).await.is_err() {
                            break;
                        }
                    }
                    // No pending question producer: keep the event stream alive.
                    Err(RecvError::Closed) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            incoming = receiver.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let parsed: Value = match serde_json::from_str(text.as_str()) {
                            Ok(v) => v,
                            Err(e) => {
                                if send_error(&mut sender, format!("invalid json: {e}")).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                        };
                        let command = parsed.get("type").and_then(|v| v.as_str()).unwrap_or("");
                        let outcome: std::result::Result<(), ()> = match command {
                            "steer" => {
                                let prompt = parsed
                                    .get("text")
                                    .or_else(|| parsed.get("prompt"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .trim()
                                    .to_string();
                                if prompt.is_empty() {
                                    send_error(&mut sender, "steer text is required").await
                                } else if state.turn_lock.try_lock().is_err() {
                                    state.runtime.steer(&prompt);
                                    send_json(&mut sender, &json!({"type": "steer", "ok": true, "queued": true})).await
                                } else {
                                    let runtime = state.runtime.clone();
                                    let lock = state.turn_lock.clone();
                                    turn_task = Some(tokio::spawn(async move {
                                        let _guard = lock.lock().await;
                                        if let Err(e) = runtime.run_turn(&prompt).await {
                                            tracing::warn!("ws turn failed: {e}");
                                        }
                                    }));
                                    send_json(&mut sender, &json!({"type": "steer", "ok": true, "queued": false})).await
                                }
                            }
                            "follow_up" => {
                                let prompt = parsed
                                    .get("text")
                                    .or_else(|| parsed.get("prompt"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .trim()
                                    .to_string();
                                if prompt.is_empty() {
                                    send_error(&mut sender, "follow_up text is required").await
                                } else if state.turn_lock.try_lock().is_err() {
                                    state.runtime.follow_up(&prompt);
                                    send_json(&mut sender, &json!({"type": "follow_up", "ok": true, "queued": true})).await
                                } else {
                                    let runtime = state.runtime.clone();
                                    let lock = state.turn_lock.clone();
                                    turn_task = Some(tokio::spawn(async move {
                                        let _guard = lock.lock().await;
                                        if let Err(e) = runtime.run_turn(&prompt).await {
                                            tracing::warn!("ws turn failed: {e}");
                                        }
                                    }));
                                    send_json(&mut sender, &json!({"type": "follow_up", "ok": true, "queued": false})).await
                                }
                            }
                            "prompt" => {
                                let prompt = parsed
                                    .get("text")
                                    .or_else(|| parsed.get("prompt"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .trim()
                                    .to_string();
                                let mode = parsed
                                    .get("mode")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                if prompt.is_empty() {
                                    send_error(&mut sender, "prompt text is required").await
                                } else if state.turn_lock.try_lock().is_err() {
                                    if mode.eq_ignore_ascii_case("steer") {
                                        state.runtime.steer(&prompt);
                                        send_json(&mut sender, &json!({"type": "prompt", "ok": true, "delivery": "steer"})).await
                                    } else {
                                        state.runtime.follow_up(&prompt);
                                        send_json(&mut sender, &json!({"type": "prompt", "ok": true, "delivery": "follow_up"})).await
                                    }
                                } else {
                                    let runtime = state.runtime.clone();
                                    let lock = state.turn_lock.clone();
                                    turn_task = Some(tokio::spawn(async move {
                                        let _guard = lock.lock().await;
                                        if let Err(e) = runtime.run_turn(&prompt).await {
                                            tracing::warn!("ws turn failed: {e}");
                                        }
                                    }));
                                    send_json(&mut sender, &json!({"type": "prompt", "ok": true, "delivery": "immediate"})).await
                                }
                            }
                            "cancel" => {
                                state.runtime.cancel();
                                send_json(&mut sender, &json!({"type": "cancel", "ok": true})).await
                            }
                            "abort" => {
                                if let Some(prev) = turn_task.take() {
                                    prev.abort();
                                }
                                state.runtime.cancel();
                                send_json(&mut sender, &json!({"type": "abort", "ok": true})).await
                            }
                            "ping" => send_json(&mut sender, &json!({"type": "pong"})).await,
                            "snapshot" => {
                                let mode = state.runtime.config_snapshot().mode;
                                let theme = state.config.theme.clone();
                                let snap = snapshot_json(&state.runtime, mode, theme.as_deref());
                                send_json(&mut sender, &snap).await
                            }
                            "ask_answer" => {
                                let id = parsed.get("id").and_then(|v| v.as_str()).unwrap_or("");
                                let answer = parsed
                                    .get("answer")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let ok = !id.is_empty() && state.questions.answer(id, answer);
                                send_json(
                                    &mut sender,
                                    &json!({"type": "ask_answered", "id": id, "ok": ok}),
                                )
                                .await
                            }
                            "mode" => {
                                let current = state.runtime.config_snapshot().mode;
                                let parsed_mode = match str_field(&parsed, &["value", "mode"]) {
                                    Some(raw) => match InteractionMode::parse(raw) {
                                        Some(parsed_mode) => parsed_mode,
                                        None => {
                                            let sent = send_error(
                                                &mut sender,
                                                format!(
                                                    "unknown mode: {raw} (expected ask|normal|auto)"
                                                ),
                                            )
                                            .await;
                                            if sent.is_err() {
                                                break;
                                            }
                                            continue;
                                        }
                                    },
                                    None => current.cycle(),
                                };
                                state.runtime.set_mode(parsed_mode);
                                persist_mode(&home_dir, parsed_mode);
                                send_json(
                                    &mut sender,
                                    &json!({
                                        "type": "mode",
                                        "mode": parsed_mode.label().to_ascii_lowercase()
                                    }),
                                )
                                .await
                            }
                            "model" => {
                                let model_ref = str_field(&parsed, &["model", "id"]).unwrap_or("");
                                let provider = str_field(&parsed, &["provider"]);
                                if model_ref.is_empty() {
                                    send_error(&mut sender, "model is required").await
                                } else {
                                    match state.catalog.find(provider, model_ref) {
                                        Some(model) => {
                                            let reference = model.full_ref();
                                            let provider_name = model.provider.clone();
                                            let supported: Vec<&str> = model
                                                .supported_thinking_levels()
                                                .into_iter()
                                                .map(|l| l.as_str())
                                                .collect();
                                            let cur_t = state.runtime.config_snapshot().thinking_level;
                                            let clamped = model.clamp_thinking_level(cur_t);
                                            state.runtime.set_model(model);
                                            if clamped != cur_t {
                                                state.runtime.set_thinking_level(clamped);
                                            }
                                            send_json(
                                                &mut sender,
                                                &json!({
                                                    "type": "model",
                                                    "model": reference,
                                                    "thinking_level": clamped.as_str(),
                                                    "supported_thinking_levels": supported,
                                                    "provider": provider_name,
                                                }),
                                            )
                                            .await
                                        }
                                        None => {
                                            send_error(
                                                &mut sender,
                                                format!("unknown model: {model_ref}"),
                                            )
                                            .await
                                        }
                                    }
                                }
                            }
                            "theme" => {
                                let name = parsed
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .trim()
                                    .to_string();
                                if name.is_empty() || name.chars().count() > MAX_THEME_NAME_LEN {
                                    send_error(
                                        &mut sender,
                                        format!(
                                            "invalid theme name (1-{MAX_THEME_NAME_LEN} chars)"
                                        ),
                                    )
                                    .await
                                } else {
                                    persist_theme(&home_dir, &name);
                                    send_json(&mut sender, &json!({"type": "theme", "name": name}))
                                        .await
                                }
                            }
                            other => {
                                send_error(&mut sender, format!("unknown command: {other}")).await
                            }
                        };
                        if outcome.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if sender.send(Message::Pong(p)).await.is_err() { break; }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }
    // Disconnect: never leave a turn running behind a dead socket.
    if let Some(prev) = turn_task.take() {
        prev.abort();
    }
}
