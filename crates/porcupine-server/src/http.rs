use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::Stream;
use porcupine_agent::AgentRuntime;
use porcupine_ai::ModelCatalog;
use porcupine_core::{AgentEvent, Config, PorcupineError, Result};
use porcupine_storage::SessionStore;
use porcupine_tools::tasks::TaskScheduler;
use serde::Deserialize;
use serde_json::json;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tower_http::cors::{Any, CorsLayer};

use crate::mcp::McpManager;

/// Server bind configuration.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub bind: String,
    pub port: u16,
    pub web_dir: Option<PathBuf>,
    pub cors_any: bool,
    /// Optional bearer token (`--token` / `PORCUPINE_SERVER_TOKEN`) required on
    /// all endpoints except `/api/health`.
    pub api_token: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1".to_string(),
            port: 8787,
            web_dir: None,
            cors_any: false,
            api_token: None,
        }
    }
}

/// Shared server state.
#[derive(Clone)]
pub struct AppState {
    pub runtime: Arc<AgentRuntime>,
    pub store: Option<Arc<SessionStore>>,
    pub turn_lock: Arc<Mutex<()>>,
    /// Effective configuration (home dir, cwd, defaults, scoped models).
    pub config: Arc<Config>,
    /// Model catalog snapshot (reloaded by `POST /api/models/refresh`).
    pub catalog: Arc<ModelCatalog>,
    /// Background task scheduler when running.
    pub tasks: Option<Arc<TaskScheduler>>,
    /// Connected MCP manager (behind an async mutex so routes can reload it).
    pub mcp: Option<Arc<Mutex<McpManager>>>,
    /// Bridge for `ask_question` prompts forwarded to WebSocket clients.
    pub questions: Arc<crate::ws::QuestionBroker>,
    /// Workspace snapshot manager (shadow git) for turn captures when enabled.
    pub snapshots: Option<Arc<porcupine_storage::snapshot::SnapshotManager>>,
}

impl AppState {
    /// Build a state with defaults derived from the on-disk config and catalog.
    pub fn new(runtime: Arc<AgentRuntime>, store: Option<Arc<SessionStore>>) -> Self {
        let config = Config::load_default().unwrap_or_default();
        let cache_dir = config.home_dir.join("catalog");
        let catalog =
            ModelCatalog::load_with_cache(config.model_catalog_dir.as_deref(), Some(&cache_dir))
                .unwrap_or_else(|_| ModelCatalog::builtin());
        Self {
            runtime,
            store,
            turn_lock: Arc::new(Mutex::new(())),
            config: Arc::new(config),
            catalog: Arc::new(catalog),
            tasks: None,
            mcp: None,
            questions: Arc::new(crate::ws::QuestionBroker::new()),
            snapshots: None,
        }
    }

    /// Replace the effective configuration.
    pub fn with_config(mut self, config: Config) -> Self {
        self.config = Arc::new(config);
        self
    }

    /// Replace the model catalog.
    pub fn with_catalog(mut self, catalog: ModelCatalog) -> Self {
        self.catalog = Arc::new(catalog);
        self
    }

    /// Attach the running task scheduler.
    pub fn with_tasks(mut self, tasks: Arc<TaskScheduler>) -> Self {
        self.tasks = Some(tasks);
        self
    }

    /// Attach the connected MCP manager.
    pub fn with_mcp(mut self, mcp: Arc<Mutex<McpManager>>) -> Self {
        self.mcp = Some(mcp);
        self
    }

    /// Attach a shared `ask_question` broker (e.g. the one wired into the CLI's
    /// `AskQuestionCallback` in serve mode).
    pub fn with_questions(mut self, questions: Arc<crate::ws::QuestionBroker>) -> Self {
        self.questions = questions;
        self
    }

    /// Attach the workspace snapshot manager used to capture before turns.
    pub fn with_snapshots(
        mut self,
        snapshots: Arc<porcupine_storage::snapshot::SnapshotManager>,
    ) -> Self {
        self.snapshots = Some(snapshots);
        self
    }
}

/// Handle to a running server task.
pub struct ServerHandle {
    pub addr: SocketAddr,
    shutdown: CancellationToken,
    join: Option<tokio::task::JoinHandle<()>>,
}

impl ServerHandle {
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn ws_url(&self) -> String {
        format!("ws://{}/ws", self.addr)
    }

    /// Gracefully stop the server and wait for the task to finish.
    pub async fn stop(mut self) {
        self.shutdown.cancel();
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }
}

#[derive(Debug)]
struct ApiError(PorcupineError);

impl From<PorcupineError> for ApiError {
    fn from(e: PorcupineError) -> Self {
        ApiError(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let code = self.0.code();
        let status = match &self.0 {
            PorcupineError::NotFound(_) => StatusCode::NOT_FOUND,
            PorcupineError::Auth(_) | PorcupineError::ApprovalDenied(_) => StatusCode::FORBIDDEN,
            PorcupineError::ToolNotFound(_) => StatusCode::NOT_FOUND,
            PorcupineError::Provider { .. } => StatusCode::BAD_GATEWAY,
            PorcupineError::Timeout(_) => StatusCode::GATEWAY_TIMEOUT,
            PorcupineError::Cancelled => StatusCode::REQUEST_TIMEOUT,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (
            status,
            Json(json!({"error": self.0.to_string(), "code": code})),
        )
            .into_response()
    }
}

/// Build the full headless axum router (API routes + WebSocket RPC).
pub fn build_router(state: AppState, web_dir: Option<&Path>, cors_any: bool) -> Router {
    build_router_with_token(state, web_dir, cors_any, None)
}

/// Build the full headless axum router with optional bearer-token enforcement.
pub fn build_router_with_token(
    state: AppState,
    _web_dir: Option<&Path>,
    cors_any: bool,
    api_token: Option<String>,
) -> Router {
    let api = Router::new()
        .route("/api/health", get(health))
        .route("/api/session", get(current_session))
        .route("/api/plan", get(plan))
        .route("/api/subagents", get(subagents))
        .route("/api/sessions", get(list_sessions))
        .route("/api/sessions/{id}", get(get_session))
        .route("/api/sessions/{id}/prompt", post(session_prompt))
        .route("/api/prompt", post(current_prompt))
        .route("/api/cancel", post(cancel))
        .route("/api/events", get(events_sse))
        .route("/api/ws", get(crate::ws::ws_api_handler))
        .route("/ws", get(crate::ws::ws_api_handler))
        .merge(crate::routes::router());

    let mut router = api.with_state(state).fallback(not_found);

    if let Some(expected) = api_token.filter(|t| !t.trim().is_empty()) {
        let expected = Arc::new(expected);
        router = router.layer(axum::middleware::from_fn(
            move |req: axum::http::Request<axum::body::Body>, next: axum::middleware::Next| {
                let expected = expected.clone();
                async move {
                    if req.uri().path() == "/api/health" {
                        return next.run(req).await;
                    }
                    let bearer_ok = req
                        .headers()
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.strip_prefix("Bearer "))
                        .is_some_and(|tok| tok == expected.as_str());
                    let query_ok = req.uri().query().is_some_and(|q| {
                        q.split('&').any(|pair| {
                            pair.strip_prefix("token=")
                                .is_some_and(|tok| tok == expected.as_str())
                        })
                    });
                    if bearer_ok || query_ok {
                        next.run(req).await
                    } else {
                        (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"error": "missing or invalid bearer token", "code": "unauthorized"})),
                        )
                            .into_response()
                    }
                }
            },
        ));
    }

    let cors = if cors_any {
        CorsLayer::new()
            .allow_origin(Any)
            .allow_methods(Any)
            .allow_headers(Any)
    } else {
        CorsLayer::new()
    };
    router.layer(cors)
}

async fn not_found() -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error": "not found", "code": "not_found"})),
    )
}

/// Bind and serve the HTTP/WS server in a background task.
pub async fn serve_http(
    config: ServerConfig,
    runtime: Arc<AgentRuntime>,
    store: Option<Arc<SessionStore>>,
) -> Result<ServerHandle> {
    let state = AppState::new(runtime, store);
    serve_http_with(config, state).await
}

/// Bind and serve the HTTP/WS server with a caller-built [`AppState`]
/// (config, model catalog, task scheduler and MCP manager attached).
pub async fn serve_http_with(config: ServerConfig, state: AppState) -> Result<ServerHandle> {
    let listener = tokio::net::TcpListener::bind((config.bind.as_str(), config.port))
        .await
        .map_err(|e| {
            PorcupineError::Network(format!("bind {}:{}: {e}", config.bind, config.port))
        })?;
    let addr = listener
        .local_addr()
        .map_err(|e| PorcupineError::Network(format!("local_addr: {e}")))?;
    let app = build_router_with_token(
        state,
        config.web_dir.as_deref(),
        config.cors_any,
        config.api_token.clone(),
    );
    let shutdown = CancellationToken::new();
    let shutdown_child = shutdown.clone();
    let join = tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            shutdown_child.cancelled().await;
        });
        if let Err(e) = server.await {
            tracing::error!("http server error: {e}");
        }
    });
    Ok(ServerHandle {
        addr,
        shutdown,
        join: Some(join),
    })
}

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    let model = state.runtime.model();
    Json(json!({
        "status": "ok",
        "name": "porcupine-rs",
        "version": env!("CARGO_PKG_VERSION"),
        "contract": porcupine_core::CONTRACT_VERSION,
        "session_id": state.runtime.session_id(),
        "model": model.full_ref(),
        "provider": model.provider.as_str(),
        "api": model.api.as_str(),
        "cwd": state.runtime.config_snapshot().cwd.to_string_lossy(),
        "mode": state.runtime.config_snapshot().mode.label(),
    }))
}

async fn current_session(State(state): State<AppState>) -> Json<serde_json::Value> {
    let rt = &state.runtime;
    let cfg = rt.config_snapshot();
    let messages = rt.messages();
    Json(json!({
        "id": rt.session_id(),
        "model": rt.model().full_ref(),
        "cwd": cfg.cwd.to_string_lossy(),
        "mode": format!("{:?}", cfg.mode).to_lowercase(),
        "plan": rt.plan(),
        "subagents": rt.subagents(),
        "usage": rt.usage(),
        "cost_usd": rt.cost_usd(),
        "context_window": rt.model().context_window,
        "message_count": messages.len(),
        "messages": messages,
    }))
}

async fn plan(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({ "plan": state.runtime.plan() }))
}

async fn subagents(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({ "subagents": state.runtime.subagents() }))
}

async fn list_sessions(
    State(state): State<AppState>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    let sessions = match &state.store {
        Some(store) => store.list_sessions()?,
        None => Vec::new(),
    };
    Ok(Json(json!({ "sessions": sessions })))
}

async fn get_session(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    if id == state.runtime.session_id() {
        let rt = &state.runtime;
        return Ok(Json(json!({
            "session": {
                "id": rt.session_id(),
                "model": rt.model().full_ref(),
                "cwd": rt.config_snapshot().cwd.to_string_lossy(),
            },
            "messages": rt.messages(),
            "plan": rt.plan(),
        })));
    }
    let store = state
        .store
        .as_ref()
        .ok_or_else(|| PorcupineError::NotFound(format!("session {id} (no session store)")))?;
    let session = store
        .get_session(&id)?
        .ok_or_else(|| PorcupineError::NotFound(format!("session {id}")))?;
    let messages = store.messages(&id)?;
    let plan = store.latest_plan(&id)?;
    Ok(Json(json!({
        "session": session,
        "messages": messages,
        "plan": plan,
    })))
}

#[derive(Debug, Deserialize)]
struct PromptBody {
    prompt: String,
    #[serde(default)]
    wait: bool,
}

async fn current_prompt(
    State(state): State<AppState>,
    Json(body): Json<PromptBody>,
) -> std::result::Result<Response, ApiError> {
    let id = state.runtime.session_id().to_string();
    run_prompt(state, id, body).await
}

async fn session_prompt(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<PromptBody>,
) -> std::result::Result<Response, ApiError> {
    if id != state.runtime.session_id() {
        return Err(PorcupineError::NotFound(format!(
            "session {id} is not attached to this runtime (active: {})",
            state.runtime.session_id()
        ))
        .into());
    }
    run_prompt(state, id, body).await
}

async fn run_prompt(
    state: AppState,
    session_id: String,
    body: PromptBody,
) -> std::result::Result<Response, ApiError> {
    let prompt = body.prompt.trim().to_string();
    if prompt.is_empty() {
        return Err(PorcupineError::Other("prompt must not be empty".to_string()).into());
    }
    if body.wait {
        let _guard = state.turn_lock.lock().await;
        let outcome = state.runtime.run_turn(&prompt).await?;
        Ok(Json(json!({
            "status": "completed",
            "session_id": session_id,
            "outcome": outcome,
        }))
        .into_response())
    } else {
        let runtime = state.runtime.clone();
        let lock = state.turn_lock.clone();
        tokio::spawn(async move {
            let _guard = lock.lock().await;
            if let Err(e) = runtime.run_turn(&prompt).await {
                tracing::warn!("turn failed: {e}");
            }
        });
        Ok((
            StatusCode::ACCEPTED,
            Json(json!({
                "status": "queued",
                "session_id": session_id,
                "events": "/api/events",
                "ws": "/ws",
            })),
        )
            .into_response())
    }
}

async fn cancel(State(state): State<AppState>) -> Json<serde_json::Value> {
    state.runtime.cancel();
    Json(json!({"status": "cancelling"}))
}

async fn events_sse(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = std::result::Result<Event, Infallible>>> {
    let rx = state.runtime.subscribe();
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        match rx.recv().await {
            Ok(ev) => {
                let data = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".to_string());
                Some((Ok(Event::default().event("agent").data(data)), rx))
            }
            Err(RecvError::Lagged(skipped)) => {
                let data = json!({"type": "lagged", "skipped": skipped}).to_string();
                Some((Ok(Event::default().event("agent").data(data)), rx))
            }
            Err(RecvError::Closed) => None,
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Convenience helper for tests/CLI: subscribe to agent events as a stream of JSON strings.
pub fn event_stream_json(
    rx: tokio::sync::broadcast::Receiver<AgentEvent>,
) -> impl Stream<Item = String> {
    futures_util::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(ev) => return Some((serde_json::to_string(&ev).unwrap_or_default(), rx)),
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return None,
            }
        }
    })
}
