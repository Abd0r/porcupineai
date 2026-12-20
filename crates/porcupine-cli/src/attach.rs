//! Client attach mode: `porcupine-rs attach <url>` drives the native TUI
//! against an already-running `porcupine-rs serve` instead of building a local
//! [`porcupine_agent::AgentRuntime`].
//!
//! The wire contract is the server's ([`porcupine_server::ws`]) WebSocket
//! protocol plus two read-only HTTP endpoints:
//!
//! * `GET /api/sessions` -> `{"sessions": [...]}` (used for the `/resume`
//!   picker).
//! * `GET /api/settings` -> the effective [`porcupine_core::Config`] JSON
//!   (theme, HUD mode, thinking level, mode).
//!
//! Everything the client sees arrives on `WS <base>/api/ws`:
//!
//! | frame | client behaviour |
//! |-------|------------------|
//! | `snapshot` | adopt session id / model label / mode / theme |
//! | [`porcupine_core::AgentEvent`] | forwarded to `TuiApp::handle_agent_event` |
//! | `ask_question` | opens the TUI ask modal and remembers the question id |
//! | `lagged` | notice ("dropped N events") |
//! | `pong` / `error` / acks | notice |
//!
//! A dropped socket never ends the session: the event loop calls
//! [`AttachClient::reconnect`] with a small backoff and resumes rendering once a
//! fresh snapshot lands. The server keeps the session state, so nothing is lost
//! but the frames that were in flight.
//!
//! [`AttachClient`] is deliberately transport-only (no terminal, no globals) so
//! the round-trip can be exercised in-process against a real server; see the
//! tests at the bottom of this file.
//!
//! The `attach` subcommand in `main.rs` is what calls [`run_attach`]; until it
//! does, everything here is reachable only from the tests, so dead-code
//! warnings are silenced module-wide rather than per item.
#![allow(dead_code)]

use futures_util::{SinkExt, StreamExt};
use porcupine_core::{AgentEvent, HudMode, InteractionMode, PorcupineError, Result, ThinkingLevel};
use porcupine_tui::{spawn_input_reader, TuiApp, TuiIntent, TuiOptions, TuiTerminal};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// Sink half of the WebSocket stream.
type WsSink = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    WsMessage,
>;

/// Source half of the WebSocket stream.
type WsSource = futures_util::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
>;

/// How long a single HTTP request may take before it is abandoned.
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// Backoff schedule for reconnects after the socket drops, in milliseconds.
const RECONNECT_BACKOFF_MS: &[u64] = &[250, 500, 1_000, 2_000, 3_000];
/// Frame budget for the attach loop (mirrors `run_tui`).
const FRAME_BUDGET: Duration = Duration::from_micros(8_333);

/// Normalise a user-supplied server URL into the HTTP base the API lives on.
///
/// * `ws://` / `wss://` become `http://` / `https://`.
/// * A trailing `/` is stripped; a trailing `/api` or `/api/ws` is removed so
///   callers may paste the WebSocket URL too.
/// * A missing scheme defaults to `http://`.
fn normalise_base_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_scheme = if let Some(rest) = trimmed.strip_prefix("ws://") {
        format!("http://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let mut base = without_scheme.trim_end_matches('/').to_string();
    for suffix in ["/api/ws", "/ws", "/api"] {
        if let Some(stripped) = base.strip_suffix(suffix) {
            base = stripped.trim_end_matches('/').to_string();
            break;
        }
    }
    base
}

/// Derive the WebSocket endpoint (`<ws-base>/api/ws`) from an HTTP base URL.
fn websocket_url(base: &str) -> String {
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}/api/ws")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}/api/ws")
    } else if base.starts_with("ws://") || base.starts_with("wss://") {
        format!("{base}/api/ws")
    } else {
        format!("ws://{base}/api/ws")
    }
}

/// A live client connection to a `porcupine-rs serve` instance.
///
/// Cheap to hold: one WebSocket (split into a sink + source) plus an HTTP
/// client for the two read endpoints.
pub struct AttachClient {
    /// HTTP base URL, e.g. `http://127.0.0.1:8787`.
    base: String,
    /// WebSocket URL, e.g. `ws://127.0.0.1:8787/api/ws`.
    ws: String,
    http: reqwest::Client,
    sink: WsSink,
    source: WsSource,
    /// The most recent `snapshot` frame seen on this connection.
    last_snapshot: Option<Value>,
}

impl AttachClient {
    /// Connect to `base_url` and open the WebSocket.
    ///
    /// `base_url` may be `http(s)://host:port`, `ws(s)://host:port` or the
    /// WebSocket endpoint itself (`.../api/ws`); it is normalised by
    /// [`normalise_base_url`]. The server's first frame (the `snapshot`) stays
    /// queued for [`AttachClient::snapshot`] / [`AttachClient::next_frame`].
    pub async fn connect(base_url: &str) -> Result<Self> {
        let base = normalise_base_url(base_url);
        let ws = websocket_url(&base);
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|e| PorcupineError::Network(format!("http client: {e}")))?;
        let (sink, source) = open_socket(&ws).await?;
        Ok(Self {
            base,
            ws,
            http,
            sink,
            source,
            last_snapshot: None,
        })
    }

    /// The WebSocket URL this client is (or was last) connected to.
    pub fn ws_url(&self) -> &str {
        &self.ws
    }

    /// The normalised HTTP base URL (for the read-only endpoints).
    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// The most recent `snapshot` frame, when one has been observed through
    /// [`AttachClient::next_frame`].
    pub fn last_snapshot(&self) -> Option<&Value> {
        self.last_snapshot.as_ref()
    }

    /// Read the next JSON frame, remembering `snapshot` frames.
    async fn read_frame(&mut self) -> Result<Option<Value>> {
        let frame = self.next_frame().await?;
        if let Some(value) = &frame {
            if value.get("type").and_then(Value::as_str) == Some("snapshot") {
                self.last_snapshot = Some(value.clone());
            }
        }
        Ok(frame)
    }

    /// Wait for the next `snapshot` frame (the first frame after connecting and
    /// after every reconnect). Non-snapshot frames read on the way are
    /// tolerated but discarded.
    pub async fn snapshot(&mut self) -> Result<Value> {
        loop {
            match self.read_frame().await? {
                Some(value) if value.get("type").and_then(Value::as_str) == Some("snapshot") => {
                    return Ok(value)
                }
                Some(_) => continue,
                None => {
                    return Err(PorcupineError::Protocol(
                        "websocket closed before a snapshot frame arrived".to_string(),
                    ))
                }
            }
        }
    }

    /// `GET /api/sessions` — the stored session list.
    pub async fn list_sessions(&self) -> Result<Value> {
        self.get_json(&format!("{}/api/sessions", self.base)).await
    }

    /// `GET /api/settings` — the server's effective configuration JSON.
    pub async fn get_settings(&self) -> Result<Value> {
        self.get_json(&format!("{}/api/settings", self.base)).await
    }

    async fn get_json(&self, url: &str) -> Result<Value> {
        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| PorcupineError::Network(format!("GET {url}: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(PorcupineError::Network(format!(
                "GET {url} returned {status}: {}",
                body.trim()
            )));
        }
        response
            .json::<Value>()
            .await
            .map_err(|e| PorcupineError::Protocol(format!("GET {url}: invalid json: {e}")))
    }

    /// Send one JSON command frame.
    async fn send(&mut self, frame: Value) -> Result<()> {
        self.sink
            .send(WsMessage::Text(frame.to_string().into()))
            .await
            .map_err(|e| PorcupineError::Network(format!("websocket send failed: {e}")))
    }

    /// Ask the server to run a turn: `{"type":"prompt","text":...}`.
    pub async fn send_prompt(&mut self, text: &str) -> Result<()> {
        self.send(json!({"type": "prompt", "text": text})).await
    }

    /// Cancel the running turn: `{"type":"cancel"}`.
    pub async fn send_cancel(&mut self) -> Result<()> {
        self.send(json!({"type": "cancel"})).await
    }

    /// Answer a pending `ask_question` prompt.
    pub async fn send_ask_answer(&mut self, id: &str, answer: &str) -> Result<()> {
        self.send(json!({"type": "ask_answer", "id": id, "answer": answer}))
            .await
    }

    /// Cycle or set the interaction mode (`{"type":"mode","value":...}`).
    ///
    /// An empty `value` asks the server to cycle to the next mode.
    pub async fn send_mode(&mut self, value: &str) -> Result<()> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            self.send(json!({"type": "mode"})).await
        } else {
            self.send(json!({"type": "mode", "value": trimmed})).await
        }
    }

    /// Switch the model: `{"type":"model","provider":...,"model":...}`.
    pub async fn send_model(&mut self, provider: Option<&str>, model: &str) -> Result<()> {
        let mut frame = json!({"type": "model", "model": model});
        if let Some(provider) = provider.map(str::trim).filter(|p| !p.is_empty()) {
            frame["provider"] = Value::String(provider.to_string());
        }
        self.send(frame).await
    }

    /// Request a fresh snapshot frame (`{"type":"snapshot"}`).
    pub async fn request_snapshot(&mut self) -> Result<()> {
        self.send(json!({"type": "snapshot"})).await
    }

    /// Ping the server (`{"type":"ping"}` -> `{"type":"pong"}`).
    pub async fn ping(&mut self) -> Result<()> {
        self.send(json!({"type": "ping"})).await
    }

    /// Read the next JSON frame from the WebSocket. `Ok(None)` means the
    /// socket closed (or the server sent a non-JSON frame); the caller decides
    /// whether to reconnect.
    pub async fn next_frame(&mut self) -> Result<Option<Value>> {
        loop {
            match self.source.next().await {
                Some(Ok(WsMessage::Text(text))) => {
                    let value: Value = serde_json::from_str(text.as_str()).map_err(|e| {
                        PorcupineError::Protocol(format!("invalid frame from server: {e}"))
                    })?;
                    return Ok(Some(value));
                }
                Some(Ok(WsMessage::Ping(payload))) => {
                    // Keep the socket alive even though the server also pings.
                    let _ = self.sink.send(WsMessage::Pong(payload)).await;
                    continue;
                }
                Some(Ok(WsMessage::Pong(_))) => continue,
                Some(Ok(WsMessage::Close(_))) | None => return Ok(None),
                Some(Ok(_)) => continue,
                Some(Err(e)) => {
                    return Err(PorcupineError::Network(format!(
                        "websocket read failed: {e}"
                    )))
                }
            }
        }
    }

    /// Re-open the WebSocket (the server keeps the session state) and wait for
    /// the fresh `snapshot` frame that always follows a connect.
    pub async fn reconnect(&mut self) -> Result<()> {
        let (sink, source) = open_socket(&self.ws).await?;
        self.sink = sink;
        self.source = source;
        self.last_snapshot = None;
        let snapshot = self.snapshot().await?;
        tracing::debug!(
            session = snapshot.get("session_id").and_then(|v| v.as_str()),
            "reattached to server"
        );
        Ok(())
    }

    /// Best-effort clean shutdown: close the socket and wait briefly for the
    /// close handshake. Never fails.
    pub async fn shutdown(&mut self) {
        let _ = self.sink.send(WsMessage::Close(None)).await;
        let _ = tokio::time::timeout(Duration::from_millis(200), self.sink.close()).await;
    }
}

/// Open a WebSocket and split it into its sink/source halves.
async fn open_socket(ws_url: &str) -> Result<(WsSink, WsSource)> {
    let (stream, _response) = tokio_tungstenite::connect_async(ws_url)
        .await
        .map_err(|e| PorcupineError::Network(format!("connect {ws_url}: {e}")))?;
    Ok(stream.split())
}

// ---------------------------------------------------------------------------
// TUI driver
// ---------------------------------------------------------------------------

/// View of a `snapshot` frame the TUI cares about.
#[derive(Debug, Clone, Default, PartialEq)]
struct SnapshotView {
    session_id: Option<String>,
    model: Option<String>,
    mode: Option<InteractionMode>,
    theme: Option<String>,
    context_window: Option<u64>,
    usage: Option<porcupine_core::Usage>,
    cost_usd: Option<f64>,
}

impl SnapshotView {
    fn from_frame(value: &Value) -> Self {
        let text = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let mode = text("mode").and_then(|raw| InteractionMode::parse(&raw));
        let usage = value
            .get("usage")
            .and_then(|u| serde_json::from_value::<porcupine_core::Usage>(u.clone()).ok());
        let context_window = usage.as_ref().map(|u| u.prompt_tokens()).filter(|n| *n > 0);
        Self {
            session_id: text("session_id"),
            model: text("model"),
            mode,
            theme: text("theme"),
            context_window,
            usage,
            cost_usd: value.get("cost_usd").and_then(Value::as_f64),
        }
    }
}

/// The `ask_question` prompt carried on a WS frame.
#[derive(Debug, Clone, PartialEq)]
struct AskPrompt {
    id: String,
    question: String,
    options: Vec<String>,
    allow_free_text: bool,
}

impl AskPrompt {
    fn from_frame(value: &Value) -> Option<Self> {
        let id = value.get("id").and_then(Value::as_str)?.to_string();
        let question = value
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let options = value
            .get("options")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let allow_free_text = value
            .get("allow_free_text")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Some(Self {
            id,
            question,
            options,
            allow_free_text,
        })
    }
}

/// What one WebSocket frame means for the TUI.
#[derive(Debug, Clone)]
enum FrameAction {
    /// A `snapshot` frame: adopt session/model/mode/theme.
    Snapshot(SnapshotView),
    /// An [`AgentEvent`] to hand to `TuiApp::handle_agent_event`.
    Event(Box<AgentEvent>),
    /// An `ask_question` prompt to open the ask modal for.
    Ask(AskPrompt),
    /// A short human-readable notice (`pong`, `error`, `lagged`, acks).
    Notice(String),
    /// A frame the TUI has nothing to do with.
    Ignore,
}

/// Classify one server frame. Unknown `type` values are ignored rather than
/// fatal so a newer server can add frames without breaking older clients.
fn classify_frame(value: &Value) -> FrameAction {
    let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "snapshot" => FrameAction::Snapshot(SnapshotView::from_frame(value)),
        "ask_question" => match AskPrompt::from_frame(value) {
            Some(prompt) => FrameAction::Ask(prompt),
            None => FrameAction::Ignore,
        },
        "lagged" => {
            let skipped = value.get("skipped").and_then(Value::as_u64).unwrap_or(0);
            FrameAction::Notice(format!(
                "server event stream dropped {skipped} frame(s); state may be stale"
            ))
        }
        "pong" => FrameAction::Notice("server pong".to_string()),
        "error" => {
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown server error");
            FrameAction::Notice(format!("server error: {message}"))
        }
        "ask_answered" => {
            let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);
            if ok {
                FrameAction::Notice("answer delivered".to_string())
            } else {
                FrameAction::Notice("answer rejected: no matching pending question".to_string())
            }
        }
        "mode" => {
            let mode = value.get("mode").and_then(Value::as_str).unwrap_or("");
            FrameAction::Notice(format!("mode: {mode}"))
        }
        "model" => {
            let model = value.get("model").and_then(Value::as_str).unwrap_or("");
            FrameAction::Notice(format!("model: {model}"))
        }
        "theme" => {
            let name = value.get("name").and_then(Value::as_str).unwrap_or("");
            FrameAction::Notice(format!("theme: {name}"))
        }
        "prompt" | "cancel" | "abort" => FrameAction::Ignore,
        _ => match serde_json::from_value::<AgentEvent>(value.clone()) {
            Ok(event) => FrameAction::Event(Box::new(event)),
            Err(_) => FrameAction::Ignore,
        },
    }
}

/// Build the TUI options for an attach session from the server's settings and
/// snapshot. Everything the local CLI would derive from disk falls back to the
/// server's values (or `TuiOptions::default()`) because the client has no
/// local runtime.
fn build_attach_options(
    settings: &Value,
    snapshot: &SnapshotView,
    url: &str,
    version: &str,
) -> TuiOptions {
    let cwd = settings
        .get("cwd")
        .and_then(Value::as_str)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let thinking = settings
        .get("thinking_level")
        .and_then(Value::as_str)
        .and_then(ThinkingLevel::parse)
        .unwrap_or(ThinkingLevel::Medium);
    let hud_mode = settings
        .get("hud_mode")
        .and_then(Value::as_str)
        .and_then(HudMode::parse)
        .unwrap_or(HudMode::Cockpit);
    let mode = snapshot
        .mode
        .or_else(|| {
            settings
                .get("mode")
                .and_then(Value::as_str)
                .and_then(InteractionMode::parse)
        })
        .unwrap_or(InteractionMode::Normal);
    let model_label = snapshot
        .model
        .clone()
        .or_else(|| {
            settings
                .get("default_model")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "remote".to_string());
    let session = snapshot
        .session_id
        .clone()
        .unwrap_or_else(|| "unknown".to_string());
    TuiOptions {
        cwd,
        git_branch: None,
        model_label,
        thinking_level: thinking,
        mode,
        hud_mode,
        version: version.to_string(),
        startup_summary: format!("attached to {url} - session {session}"),
    }
}

/// The theme the server reports (falling back to the local settings copy).
fn attach_theme(settings: &Value, snapshot: &SnapshotView) -> Option<String> {
    snapshot.theme.clone().or_else(|| {
        settings
            .get("theme")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

/// Model choices derived from `GET /api/sessions`-adjacent data are not needed
/// for attach: the server owns the catalog. This helper is kept so the picker
/// still has the active model when the `/model` modal opens.
fn seed_model_choices(snapshot: &SnapshotView) -> Vec<porcupine_tui::ModelChoice> {
    let Some(model_ref) = &snapshot.model else {
        return Vec::new();
    };
    let (provider, model) = match model_ref.split_once('/') {
        Some((provider, rest)) => (provider.to_string(), rest.to_string()),
        None => ("remote".to_string(), model_ref.clone()),
    };
    vec![porcupine_tui::ModelChoice {
        provider,
        model,
        label: model_ref.clone(),
        context_window: snapshot.context_window.and_then(|n| u32::try_from(n).ok()),
        badge: None,
        active: true,
    }]
}

/// Enter the alternate screen and drive the cockpit against `url` until the
/// user quits.
///
/// This is the entry point the `attach` subcommand calls. The connection
/// survives server restarts and flaky networks: a closed socket is re-opened
/// with backoff while the TUI keeps rendering and the notice line explains what
/// happened.
pub async fn run_attach(url: &str) -> Result<()> {
    let mut client = AttachClient::connect(url).await?;
    let snapshot_frame = client.snapshot().await?;
    let snapshot = SnapshotView::from_frame(&snapshot_frame);
    let settings = client.get_settings().await.unwrap_or_else(|e| {
        tracing::debug!("attach: GET /api/settings failed: {e}");
        Value::Null
    });
    // The session list is fetched for parity with the local TUI's `/resume`
    // picker; failures are non-fatal.
    let sessions = client.list_sessions().await.unwrap_or_else(|e| {
        tracing::debug!("attach: GET /api/sessions failed: {e}");
        Value::Null
    });

    let options = build_attach_options(
        &settings,
        &snapshot,
        client.base_url(),
        env!("CARGO_PKG_VERSION"),
    );
    let mut app = TuiApp::new(options);
    if let Some(window) = snapshot.context_window {
        app.set_context_window(window);
    }
    if let Some(usage) = snapshot.usage {
        app.set_usage(
            usage,
            usage.prompt_tokens(),
            snapshot.context_window.unwrap_or(0),
            snapshot.cost_usd.unwrap_or(0.0),
        );
    }
    app.set_model_choices(seed_model_choices(&snapshot));
    app.set_session_choices(attach_session_choices(&sessions));
    if let Some(theme) = attach_theme(&settings, &snapshot) {
        let applied = porcupine_tui::theme::set_theme(&theme);
        if !applied {
            app.push_notice(&format!(
                "unknown theme '{theme}' on the server; using the local default"
            ));
        }
    }
    if let Some(mode) = snapshot.mode {
        app.set_mode(mode);
    }

    run_attach_loop(&mut client, &mut app).await
}

/// `/resume` picker rows derived from `GET /api/sessions` (`SessionInfo` JSON).
fn attach_session_choices(sessions: &Value) -> Vec<porcupine_tui::SessionChoice> {
    let rows = sessions
        .get("sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    rows.into_iter()
        .filter_map(|row| {
            let id = row.get("id").and_then(|v| v.as_str())?.to_string();
            let timestamp = row
                .get("updated_at")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_default();
            let preview = row
                .get("title")
                .and_then(|v| v.as_str())
                .or_else(|| row.get("model").and_then(|v| v.as_str()))
                .unwrap_or("(untitled)")
                .to_string();
            Some(porcupine_tui::SessionChoice {
                id,
                timestamp,
                message_count: row
                    .get("message_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as usize,
                preview,
            })
        })
        .collect()
}

/// The attach event loop: input events, server frames and the animation tick.
///
/// Kept separate from [`run_attach`] so it can be reasoned about (and driven by
/// tests) without a TTY.
async fn run_attach_loop(client: &mut AttachClient, app: &mut TuiApp) -> Result<()> {
    let mut terminal = TuiTerminal::enter()?;
    let mut input_rx = spawn_input_reader();
    let mut tick = tokio::time::interval(Duration::from_millis(66));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = true;
    let mut last_draw = tokio::time::Instant::now()
        .checked_sub(FRAME_BUDGET)
        .unwrap_or_else(tokio::time::Instant::now);
    let mut reconnect_attempt: usize = 0;
    // The id of the question currently shown in the ask modal, so a stale
    // answer is not sent for a question the server already dropped.
    let mut open_question: Option<String> = None;

    'outer: loop {
        let now = tokio::time::Instant::now();
        if dirty && now.duration_since(last_draw) >= FRAME_BUDGET {
            terminal.draw(app)?;
            app.commit_scroll_pin();
            last_draw = tokio::time::Instant::now();
            dirty = false;
        }
        let animate = app.needs_animation_tick();
        let wait_frame = dirty;
        let next_frame_at = last_draw + FRAME_BUDGET;

        enum LoopEvent {
            Frame(Result<Option<Value>>),
            Input(Option<crossterm::event::Event>),
            Tick,
            FrameFlush,
        }

        let loop_event = tokio::select! {
            biased;
            frame = client.next_frame() => LoopEvent::Frame(frame),
            input = input_rx.recv() => LoopEvent::Input(input),
            _ = tokio::time::sleep_until(next_frame_at), if wait_frame => LoopEvent::FrameFlush,
            _ = tick.tick(), if animate => LoopEvent::Tick,
        };

        match loop_event {
            LoopEvent::Frame(Ok(Some(value))) => match classify_frame(&value) {
                FrameAction::Snapshot(view) => {
                    adopt_snapshot(app, &view);
                    reconnect_attempt = 0;
                    dirty = true;
                }
                FrameAction::Event(event) => {
                    app.handle_agent_event(*event);
                    dirty = true;
                }
                FrameAction::Ask(prompt) => {
                    app.open_ask_question(
                        prompt.id.clone(),
                        prompt.question,
                        prompt.options,
                        prompt.allow_free_text,
                    );
                    open_question = Some(prompt.id);
                    dirty = true;
                }
                FrameAction::Notice(text) => {
                    app.push_notice(&text);
                    dirty = true;
                }
                FrameAction::Ignore => {}
            },
            LoopEvent::Frame(Ok(None)) | LoopEvent::Frame(Err(_)) => {
                // The socket closed or broke: the server keeps the session, so
                // reconnect with backoff instead of exiting.
                let delay = RECONNECT_BACKOFF_MS
                    .get(reconnect_attempt)
                    .copied()
                    .unwrap_or(*RECONNECT_BACKOFF_MS.last().unwrap_or(&3_000));
                reconnect_attempt = reconnect_attempt.saturating_add(1);
                app.push_notice(&format!(
                    "connection to the server was lost; reconnecting (attempt {reconnect_attempt})"
                ));
                app.set_working(false);
                terminal.draw(app)?;
                tokio::time::sleep(Duration::from_millis(delay)).await;
                match client.reconnect().await {
                    Ok(()) => {
                        app.push_notice("reconnected");
                        match client.snapshot().await {
                            Ok(frame) => adopt_snapshot(app, &SnapshotView::from_frame(&frame)),
                            Err(e) => app.push_notice(&format!("snapshot failed: {e}")),
                        }
                        reconnect_attempt = 0;
                    }
                    Err(e) => app.push_notice(&format!("reconnect failed: {e}")),
                }
                dirty = true;
            }
            LoopEvent::Input(input) => {
                let Some(input_ev) = input else {
                    break 'outer;
                };
                let intents = match input_ev {
                    crossterm::event::Event::Key(key) => app.handle_key(key),
                    crossterm::event::Event::Mouse(mouse) => {
                        app.handle_mouse(mouse);
                        Vec::new()
                    }
                    crossterm::event::Event::Paste(text) => {
                        app.handle_paste(&text);
                        Vec::new()
                    }
                    _ => Vec::new(),
                };
                dirty = true;
                for intent in intents {
                    match intent {
                        TuiIntent::Submit(text) => {
                            let text = text.trim().to_string();
                            if text.is_empty() {
                                continue;
                            }
                            if let Err(e) = client.send_prompt(&text).await {
                                app.push_notice(&format!("could not send prompt: {e}"));
                            }
                        }
                        TuiIntent::Interrupt => {
                            if let Err(e) = client.send_cancel().await {
                                app.push_notice(&format!("could not cancel: {e}"));
                            }
                        }
                        TuiIntent::AskQuestionAnswer { id, answer } => {
                            // Only forward an answer for the question the server
                            // actually asked this client.
                            if open_question
                                .as_deref()
                                .map(|open| open == id)
                                .unwrap_or(false)
                            {
                                open_question = None;
                                if let Err(e) = client.send_ask_answer(&id, &answer).await {
                                    app.push_notice(&format!("could not send answer: {e}"));
                                }
                            }
                        }
                        TuiIntent::Slash { name, args } => match name.as_str() {
                            "mode" => {
                                if let Err(e) = client.send_mode(&args).await {
                                    app.push_notice(&format!("could not set mode: {e}"));
                                }
                            }
                            "model" => {
                                // `/model provider/model` (or a bare id) — the
                                // server resolves it against its catalog.
                                let target = args.trim();
                                if !target.is_empty() {
                                    let (provider, model) = match target.split_once('/') {
                                        Some((provider, model)) => {
                                            (Some(provider), model.to_string())
                                        }
                                        None => (None, target.to_string()),
                                    };
                                    if let Err(e) = client.send_model(provider, &model).await {
                                        app.push_notice(&format!("could not set model: {e}"));
                                    }
                                }
                            }
                            other => {
                                app.push_notice(&format!(
                                    "/{other} is not available in attach mode (use /mode, /model, /theme, /quit)"
                                ));
                            }
                        },
                        TuiIntent::SetTheme(name) => {
                            if porcupine_tui::theme::set_theme(&name) {
                                app.push_notice(&format!("theme: {name} (local)"));
                            } else {
                                app.push_notice(&format!("unknown theme '{name}'"));
                            }
                        }
                        TuiIntent::SetModel { provider, model } => {
                            if let Err(e) = client
                                .send_model(Some(provider.as_str()), model.as_str())
                                .await
                            {
                                app.push_notice(&format!("could not set model: {e}"));
                            }
                        }
                        TuiIntent::Clear => {
                            app.push_notice(
                                "clear is local-only in attach mode; the server transcript is kept",
                            );
                        }
                        TuiIntent::Quit => break 'outer,
                        other => {
                            app.push_notice(&format!("{other:?} is not available in attach mode"));
                        }
                    }
                }
            }
            LoopEvent::Tick => {
                app.tick();
                dirty = true;
            }
            LoopEvent::FrameFlush => {}
        }
    }

    terminal.restore()?;
    client.shutdown().await;
    println!("detached");
    Ok(())
}

/// Apply a `snapshot` frame to the TUI: session id / model label / mode / usage.
fn adopt_snapshot(app: &mut TuiApp, view: &SnapshotView) {
    if let Some(model) = &view.model {
        let label = model
            .split_once('/')
            .map(|(_, id)| id.to_string())
            .unwrap_or_else(|| model.clone());
        app.set_model(&label, ThinkingLevel::Medium);
    }
    if let Some(mode) = view.mode {
        app.set_mode(mode);
    }
    if let Some(window) = view.context_window {
        app.set_context_window(window);
    }
    if let Some(usage) = view.usage {
        app.set_usage(
            usage,
            usage.prompt_tokens(),
            view.context_window.unwrap_or(0),
            view.cost_usd.unwrap_or(0.0),
        );
    }
    if let Some(theme) = &view.theme {
        if !porcupine_tui::theme::set_theme(theme) {
            tracing::debug!("attach: server theme '{theme}' is unknown to this client");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use porcupine_agent::{AgentConfig, AgentDeps, AgentRuntime};
    use porcupine_ai::ModelCatalog;
    use porcupine_core::{
        CompletionRequest, Config, Model, ModelCost, Provider, StreamEvent, WireApi,
    };
    use porcupine_sandbox::PolicyEngine;
    use porcupine_server::{serve_http_with, AppState, ServerConfig};
    use porcupine_storage::SessionStore;
    use porcupine_tools::ToolRegistry;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::sync::mpsc;

    /// Deterministic provider: echoes the last user message and finishes.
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

    /// In-process `porcupine-rs serve` for the attach tests: temp home +
    /// session store, echo provider, ephemeral port.
    async fn spawn_server() -> (porcupine_server::ServerHandle, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(SessionStore::open(&tmp.path().join("sessions.db")).unwrap());
        let cfg = AgentConfig {
            session_id: "attach-session".to_string(),
            model: mock_model(),
            cwd: tmp.path().to_path_buf(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: porcupine_core::ThinkingLevel::Off,
            mode: porcupine_core::InteractionMode::Normal,
            max_steps: 8,
            max_subagent_concurrency: 2,
            auto_compact_threshold: 0.85,
            no_session: false,
            session_title: Some("attach test".to_string()),
        };
        let deps = AgentDeps {
            provider: Arc::new(MockProvider {
                calls: AtomicUsize::new(0),
            }),
            store: Some(store.clone()),
            registry: ToolRegistry::core(),
            policy: Arc::new(PolicyEngine::new(porcupine_core::InteractionMode::Normal)),
            approval: None,
            sandbox: false,
        };
        let runtime = AgentRuntime::new(cfg, deps).unwrap();
        let server_cfg = Config {
            home_dir: tmp.path().to_path_buf(),
            cwd: tmp.path().to_path_buf(),
            ..Config::default()
        };
        let state = AppState::new(runtime, Some(store))
            .with_config(server_cfg)
            .with_catalog(ModelCatalog::builtin());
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
        .expect("serve in-process");
        (handle, tmp)
    }

    #[test]
    fn base_url_is_normalised_from_every_supported_form() {
        for raw in [
            "http://127.0.0.1:8787",
            "http://127.0.0.1:8787/",
            "ws://127.0.0.1:8787",
            "ws://127.0.0.1:8787/api/ws",
            "127.0.0.1:8787",
            "  127.0.0.1:8787  ",
        ] {
            assert_eq!(
                normalise_base_url(raw),
                "http://127.0.0.1:8787",
                "input {raw}"
            );
        }
        assert_eq!(
            normalise_base_url("https://cockpit.example"),
            "https://cockpit.example"
        );
        assert_eq!(
            websocket_url("http://127.0.0.1:8787"),
            "ws://127.0.0.1:8787/api/ws"
        );
        assert_eq!(
            websocket_url("https://cockpit.example"),
            "wss://cockpit.example/api/ws"
        );
    }

    #[test]
    fn frames_are_classified_into_tui_actions() {
        let snapshot = classify_frame(&json!({
            "type": "snapshot",
            "session_id": "s-1",
            "model": "mock/mock-1",
            "mode": "normal",
            "theme": "ember-neon",
        }));
        match snapshot {
            FrameAction::Snapshot(view) => {
                assert_eq!(view.session_id.as_deref(), Some("s-1"));
                assert_eq!(view.model.as_deref(), Some("mock/mock-1"));
                assert_eq!(view.mode, Some(InteractionMode::Normal));
                assert_eq!(view.theme.as_deref(), Some("ember-neon"));
            }
            other => panic!("expected snapshot, got {other:?}"),
        }

        match classify_frame(&json!({
            "type": "ask_question",
            "id": "q-1",
            "question": "which?",
            "options": ["a", "b"],
            "allow_free_text": true,
        })) {
            FrameAction::Ask(prompt) => {
                assert_eq!(prompt.id, "q-1");
                assert_eq!(prompt.options, vec!["a".to_string(), "b".to_string()]);
                assert!(prompt.allow_free_text);
            }
            other => panic!("expected ask_question, got {other:?}"),
        }

        assert!(matches!(
            classify_frame(&json!({"type": "lagged", "skipped": 3})),
            FrameAction::Notice(text) if text.contains('3')
        ));
        assert!(matches!(
            classify_frame(&json!({"type": "pong"})),
            FrameAction::Notice(_)
        ));
        assert!(matches!(
            classify_frame(&json!({"type": "error", "message": "bad command"})),
            FrameAction::Notice(text) if text.contains("bad command")
        ));
        assert!(matches!(
            classify_frame(&json!({"type": "ask_answered", "id": "x", "ok": false})),
            FrameAction::Notice(text) if text.contains("rejected")
        ));
        // An AgentEvent frame round-trips into the runtime event type.
        let event = classify_frame(&json!({
            "type": "turn_finished",
            "turn_id": "t-1",
            "session_id": "s-1",
            "text": "done",
            "stop_reason": "stop",
            "usage": {
                "input_tokens": 1,
                "output_tokens": 2,
                "cache_read_tokens": 0,
                "cache_write_tokens": 0
            },
            "cost_usd": 0.0,
        }));
        let is_turn_finished = matches!(
            &event,
            FrameAction::Event(ev) if matches!(**ev, AgentEvent::TurnFinished { .. })
        );
        assert!(
            is_turn_finished,
            "expected turn_finished event, got {event:?}"
        );
        assert!(matches!(
            classify_frame(&json!({"type": "totally-unknown", "x": 1})),
            FrameAction::Ignore
        ));
    }

    #[test]
    fn options_are_built_from_server_settings_and_snapshot() {
        let settings = json!({
            "cwd": "/srv/work",
            "thinking_level": "high",
            "hud_mode": "compact",
            "mode": "auto",
            "theme": "tokyo-night",
            "default_model": "anthropic/claude-x",
        });
        let snapshot = SnapshotView {
            session_id: Some("sess-9".to_string()),
            model: Some("mock/mock-1".to_string()),
            mode: Some(InteractionMode::Normal),
            theme: Some("synthwave".to_string()),
            context_window: Some(2048),
            usage: None,
            cost_usd: None,
        };
        let options = build_attach_options(&settings, &snapshot, "http://h:1", "9.9.9");
        assert_eq!(options.cwd, std::path::PathBuf::from("/srv/work"));
        assert_eq!(options.thinking_level, ThinkingLevel::High);
        assert_eq!(options.hud_mode, HudMode::Compact);
        // The live snapshot wins over the persisted setting.
        assert_eq!(options.mode, InteractionMode::Normal);
        assert_eq!(options.model_label, "mock/mock-1");
        assert_eq!(options.version, "9.9.9");
        assert!(options.startup_summary.contains("http://h:1"));
        assert!(options.startup_summary.contains("sess-9"));
        assert_eq!(
            attach_theme(&settings, &snapshot).as_deref(),
            Some("synthwave")
        );
        let choices = seed_model_choices(&snapshot);
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].provider, "mock");
        assert_eq!(choices[0].model, "mock-1");
        assert!(choices[0].active);
    }

    #[test]
    fn session_choices_are_derived_from_the_sessions_payload() {
        let payload = json!({
            "sessions": [
                {"id": "a", "title": "first", "updated_at": "2026-01-01", "message_count": 4},
                {"id": "b", "model": "mock/mock-1"},
                {"title": "no id"}
            ]
        });
        let choices = attach_session_choices(&payload);
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[0].id, "a");
        assert_eq!(choices[0].preview, "first");
        assert_eq!(choices[0].timestamp, "2026-01-01");
        assert_eq!(choices[0].message_count, 4);
        // A session without a title falls back to its model reference.
        assert_eq!(choices[1].preview, "mock/mock-1");
        assert_eq!(choices[1].message_count, 0);
        assert!(attach_session_choices(&Value::Null).is_empty());
    }

    #[tokio::test]
    async fn attach_roundtrip_against_an_in_process_server() {
        let (handle, _tmp) = spawn_server().await;
        let url = handle.url();
        let mut client = AttachClient::connect(&url).await.expect("connect");
        assert_eq!(
            client.ws_url(),
            format!("{}/api/ws", url.replace("http://", "ws://"))
        );

        // The first frame is always the snapshot.
        let snapshot = tokio::time::timeout(Duration::from_secs(5), client.snapshot())
            .await
            .expect("snapshot within 5s")
            .expect("snapshot frame");
        assert_eq!(snapshot["type"], "snapshot");
        assert_eq!(snapshot["session_id"], "attach-session");
        assert_eq!(snapshot["model"], "mock/mock-1");

        // Read-only HTTP endpoints.
        let sessions = client.list_sessions().await.expect("GET /api/sessions");
        assert!(sessions["sessions"].is_array(), "{sessions}");
        let settings = client.get_settings().await.expect("GET /api/settings");
        assert!(settings.get("hud_mode").is_some(), "{settings}");

        // Prompt round-trip: echo provider answers, the event stream reports it.
        client
            .send_prompt("hello attach")
            .await
            .expect("send prompt");
        let mut saw_answer = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let frame = tokio::time::timeout(Duration::from_secs(3), client.next_frame())
                .await
                .expect("frame within 3s")
                .expect("frame result");
            let Some(frame) = frame else { break };
            if frame["type"] == "turn_finished" {
                let text = frame["text"].as_str().unwrap_or_default();
                assert!(text.contains("hello attach"), "turn text: {text}");
                saw_answer = true;
                break;
            }
            if let FrameAction::Event(ev) = classify_frame(&frame) {
                if let AgentEvent::TurnFinished { text, .. } = *ev {
                    assert!(text.contains("hello attach"), "turn text: {text}");
                    saw_answer = true;
                    break;
                }
            }
        }
        assert!(saw_answer, "did not observe the mock answer");

        // Cancel is accepted even when no turn is running.
        client.send_cancel().await.expect("send cancel");

        // Mode/model commands are acknowledged by the server.
        client.send_mode("auto").await.expect("send mode");
        client
            .send_model(Some("mock"), "mock-1")
            .await
            .expect("send model");

        // An answer for a question nobody asked is rejected, not fatal.
        client
            .send_ask_answer("bogus-id", "x")
            .await
            .expect("send ask answer");
        let mut saw_ask_answered = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let frame = tokio::time::timeout(Duration::from_secs(3), client.next_frame())
                .await
                .expect("frame within 3s")
                .expect("frame result");
            let Some(frame) = frame else { break };
            if frame["type"] == "ask_answered" {
                assert_eq!(frame["ok"], false, "{frame}");
                saw_ask_answered = true;
                break;
            }
        }
        assert!(
            saw_ask_answered,
            "expected an ask_answered frame with ok:false"
        );

        // A reconnect re-opens the socket and delivers a fresh snapshot.
        client.reconnect().await.expect("reconnect");
        let fresh = client.last_snapshot().expect("snapshot after reconnect");
        assert_eq!(fresh["type"], "snapshot");
        assert_eq!(fresh["session_id"], "attach-session");
        // On-demand snapshot returns the same contract.
        let on_demand = tokio::time::timeout(Duration::from_secs(5), async {
            client.request_snapshot().await.expect("request snapshot");
            client.snapshot().await
        })
        .await
        .expect("on-demand snapshot within 5s")
        .expect("snapshot frame");
        assert_eq!(on_demand["type"], "snapshot");

        client.shutdown().await;
        handle.stop().await;
    }
}
