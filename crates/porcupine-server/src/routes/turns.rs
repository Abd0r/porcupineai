//! Turn submission, streaming, abort and compaction.
//!
//! Routes
//! ------
//! * `POST /api/sessions/{id}/messages`  -> SSE stream of one turn
//! * `POST /api/sessions/{id}/abort`     -> `202` `{ "status": "aborting" }`
//! * `POST /api/sessions/{id}/compact`   -> `200`
//!   `{ tokens_before, tokens_after, pruned_entries, strong }`
//!
//! # `POST /api/sessions/{id}/messages`
//!
//! Request body: `{ "text": "<user message>" }`.
//!
//! **Attached session.** When `{id}` equals `state.runtime.session_id()` the
//! turn runs on the shared runtime; `state.turn_lock` is held for the duration
//! so concurrent HTTP turns serialize exactly like the Phase-0
//! `POST /api/prompt` path.
//!
//! **Other sessions.** When `{id}` names a different session the handler
//! builds a throwaway [`AgentRuntime`] for that id from `state.config`, a
//! [`CredentialResolver`] rooted at `state.config.home_dir`, an
//! [`AiProvider`], `ToolRegistry::core()` and a [`PolicyEngine`] — the same
//! wiring the CLI's `make_runtime` uses — and streams that runtime's events.
//! If the model provider has no resolvable credential the request fails
//! *before* the stream opens with `424 failed_dependency` and
//! `code: "missing_credential"` so the client can trigger a login flow.
//!
//! A session id that is neither the attached session nor present in the
//! session store is `404 session_not_found`.
//!
//! ## SSE contract
//!
//! * Every [`AgentEvent`] is emitted as `event: agent` with the event's JSON
//!   as `data:`.
//! * A broadcast lag is reported as `event: agent` with
//!   `{"type":"lagged","skipped":N}` (mirrors the Phase-0 `/api/events`
//!   stream).
//! * The stream always terminates with **one** `event: done` frame whose data
//!   is `{ "status": "ok" | "error" | "cancelled", "text": "<final assistant
//!   text>", "stop_reason": "<reason>", "session_id": "<id>" }`.
//! * A `: keep-alive` comment is sent periodically so idle connections do not
//!   time out.
//!
//! Dropping the client connection drops the SSE stream, which drops the
//! in-flight turn task's handle to the client (the turn itself keeps running
//! to completion for the attached runtime, and is kept alive for the ephemeral
//! runtime until it finishes or the process exits — we never block shutdown on
//! a disconnected client).

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use futures_util::Stream;
use porcupine_agent::{AgentConfig, AgentDeps, AgentRuntime};
use porcupine_ai::{AiProvider, ModelCatalog, ProviderConfig};
use porcupine_auth::CredentialResolver;
use porcupine_core::{Config, Model, PorcupineError, Provider};
use porcupine_sandbox::PolicyEngine;
use porcupine_tools::ToolRegistry;
use serde::Deserialize;
use serde_json::json;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;

use crate::http::AppState;
use crate::routes::error::{ApiError, ApiResult};

/// Batch size of the internal event queue feeding the SSE body. Events are
/// forwarded from a broadcast receiver into this bounded channel so a slow
/// client applies back-pressure instead of silently dropping frames.
const STREAM_QUEUE: usize = 512;

/// Turn, abort and compaction routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/sessions/{id}/messages", post(post_message))
        .route("/api/sessions/{id}/abort", post(abort))
        .route("/api/sessions/{id}/compact", post(compact))
}

#[derive(Debug, Deserialize)]
struct MessageBody {
    text: String,
}

/// One outgoing SSE frame.
type SseItem = std::result::Result<Event, Infallible>;

async fn post_message(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<MessageBody>,
) -> ApiResult<Response> {
    let text = body.text.trim().to_string();
    if text.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_message",
            "message text must not be empty",
        ));
    }

    let attached = id == state.runtime.session_id();
    if !attached {
        // The session must exist in the store when a store is attached.
        match &state.store {
            Some(store) => {
                if store.get_session(&id)?.is_none() {
                    return Err(ApiError::not_found(
                        "session_not_found",
                        format!("session {id}"),
                    ));
                }
            }
            None => {
                return Err(ApiError::not_found(
                    "session_not_found",
                    format!(
                        "session {id} is not attached (active: {}) and no session store is available",
                        state.runtime.session_id()
                    ),
                ));
            }
        }
    }

    // Build the runtime that will execute the turn.
    let (runtime, lock) = if attached {
        (state.runtime.clone(), Some(state.turn_lock.clone()))
    } else {
        (ephemeral_runtime(&state, &id).await?, None)
    };

    // Subscribe *before* spawning the turn so no early event can be missed.
    let mut rx = runtime.subscribe();
    let (tx, inner) = mpsc::channel::<SseItem>(STREAM_QUEUE);
    let session_id = id.clone();

    tokio::spawn(async move {
        let _guard = match lock {
            Some(lock) => Some(lock.lock_owned().await),
            None => None,
        };

        // Kick the turn off in its own task so we can still report its outcome
        // through the oneshot below even if the event channel closes early.
        if let Some(snapshots) = &state.snapshots {
            if let Err(e) = snapshots.capture("turn") {
                tracing::warn!("snapshot capture failed: {e}");
            }
        }
        let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<TurnResult>();
        let turn_runtime = runtime.clone();
        let turn = tokio::spawn(async move {
            let outcome = turn_runtime.run_turn(&text).await;
            let _ = done_tx.send(outcome);
        });

        // Forward events until the turn task signals completion or the client
        // disconnects. `tokio::select!` keeps both sides racing so a client
        // that hangs up never wedges the forwarding loop.
        let mut forwarded = true;
        let mut outcome: Option<TurnResult> = None;
        loop {
            tokio::select! {
                biased;
                received = &mut done_rx => {
                    outcome = Some(received.unwrap_or_else(|_| {
                        Err(PorcupineError::Other("turn task panicked".to_string()))
                    }));
                    break;
                }
                ev = rx.recv() => match ev {
                    Ok(ev) => {
                        let data = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".to_string());
                        if tx
                            .send(Ok(Event::default().event("agent").data(data)))
                            .await
                            .is_err()
                        {
                            forwarded = false;
                            break;
                        }
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        let data = json!({"type": "lagged", "skipped": skipped}).to_string();
                        if tx
                            .send(Ok(Event::default().event("agent").data(data)))
                            .await
                            .is_err()
                        {
                            forwarded = false;
                            break;
                        }
                    }
                    Err(RecvError::Closed) => break,
                },
            }
        }

        // Wait for the turn outcome when we did not already grab it; a client
        // that disconnected leaves the turn running but we stop streaming.
        let outcome = match outcome {
            Some(o) => o,
            None => match done_rx.try_recv() {
                Ok(o) => o,
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                    // Client went away mid-turn: stop forwarding, do not block.
                    let _ = turn.await;
                    drop(_guard);
                    return;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    Err(PorcupineError::Other("turn task panicked".to_string()))
                }
            },
        };
        let _ = turn.await;

        let (status, text, stop_reason) = match outcome {
            Ok(outcome) => {
                if outcome.cancelled {
                    ("cancelled", outcome.text, outcome.stop_reason)
                } else {
                    ("ok", outcome.text, outcome.stop_reason)
                }
            }
            Err(_) => ("error", String::new(), "error".to_string()),
        };
        if forwarded {
            let payload = json!({
                "status": status,
                "text": text,
                "stop_reason": stop_reason,
                "session_id": session_id,
            })
            .to_string();
            let _ = tx
                .send(Ok(Event::default().event("done").data(payload)))
                .await;
        }
        // Dropping `tx` closes the stream.
    });

    let stream = mpsc_channel_stream(inner);
    Ok(Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(10))
                .text("keep-alive"),
        )
        .into_response())
}

type TurnResult = porcupine_core::Result<porcupine_agent::TurnOutcome>;

/// Adapt an [`mpsc::Receiver`] into a `Stream` for the SSE body.
fn mpsc_channel_stream(
    mut rx: mpsc::Receiver<SseItem>,
) -> impl Stream<Item = SseItem> + Send + 'static {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
}

/// Build a throwaway runtime for a non-attached session id, mirroring the
/// CLI's `make_runtime`.
async fn ephemeral_runtime(state: &AppState, session_id: &str) -> ApiResult<Arc<AgentRuntime>> {
    let cfg: &Config = &state.config;
    let model = resolve_model(state, cfg);
    let resolver = CredentialResolver::new(&cfg.home_dir);
    let credential = resolver.resolve(model.provider.as_str()).await;
    if credential.is_none() {
        return Err(ApiError::failed_dependency(
            "missing_credential",
            format!(
                "no credential configured for provider `{}`; run a login flow or store an API key",
                model.provider.as_str()
            ),
        ));
    }
    let provider_config = ProviderConfig {
        api_key: credential.map(|c| c.value),
        base_url_override: cfg.base_url.clone(),
        runtime_session_id: None,
        timeout_secs: cfg.request_timeout_secs,
        max_retries: cfg.max_retries,
        user_agent: Some(format!("porcupine-rs/{}", env!("CARGO_PKG_VERSION"))),
    };
    let provider: Arc<dyn Provider> = Arc::new(AiProvider::new(provider_config));
    let registry = ToolRegistry::core();
    let policy = Arc::new(PolicyEngine::new(cfg.mode));
    let agent_cfg = AgentConfig::from_config(cfg, model, session_id.to_string());
    let deps = AgentDeps {
        provider,
        store: state.store.clone(),
        registry,
        policy,
        approval: None,
        sandbox: cfg.sandbox,
    };
    let runtime = AgentRuntime::new(agent_cfg, deps)?;
    runtime.reload_resources(cfg);
    Ok(runtime)
}

/// Resolve the model to use for an ephemeral runtime from the effective config.
fn resolve_model(state: &AppState, cfg: &Config) -> Model {
    let catalog = ModelCatalog::load_with_cache(
        cfg.model_catalog_dir.as_deref(),
        Some(&cfg.home_dir.join("catalog")),
    )
    .unwrap_or_else(|_| (*state.catalog).clone());
    let wanted_provider = cfg.default_provider.as_deref();
    let wanted_model = cfg.default_model.as_deref();
    let mut model = wanted_model
        .and_then(|m| catalog.find(wanted_provider, m))
        .or_else(|| {
            wanted_provider.and_then(|p| {
                catalog
                    .models()
                    .into_iter()
                    .find(|m| m.provider.as_str() == p)
            })
        })
        .or_else(|| catalog.default_model())
        .unwrap_or_else(|| state.runtime.model());
    if let Some(base) = &cfg.base_url {
        model.base_url = base.clone();
    }
    model
}

async fn abort(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Response> {
    if id != state.runtime.session_id() {
        // An ephemeral runtime is created per request, so there is nothing
        // resident to cancel; report the conflict instead of pretending.
        return Err(ApiError::conflict(
            "session_not_attached",
            format!(
                "session {id} is not attached (active: {})",
                state.runtime.session_id()
            ),
        ));
    }
    state.runtime.cancel();
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "status": "aborting", "session_id": id })),
    )
        .into_response())
}

async fn compact(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Json<serde_json::Value>> {
    if id != state.runtime.session_id() {
        return Err(ApiError::conflict(
            "session_not_attached",
            format!(
                "session {id} is not attached (active: {}); compaction only applies to the live runtime",
                state.runtime.session_id()
            ),
        ));
    }
    let outcome = state.runtime.compact_now_with_summary().await;
    Ok(Json(json!({
        "tokens_before": outcome.tokens_before,
        "tokens_after": outcome.tokens_after,
        "pruned_entries": outcome.pruned_entries,
        "strong": outcome.strong,
        "session_id": id,
    })))
}
