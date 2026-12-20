//! Session CRUD routes: create, rename, delete, fork, clone, tree and export.
//!
//! Response shapes:
//!
//! * `POST /api/sessions` -> `201` `{ "session": <SessionInfo> }`
//! * `PATCH /api/sessions/{id}` -> `200` `{ "session": <SessionInfo> }`
//! * `DELETE /api/sessions/{id}` -> `200` `{ "deleted": true, "id": "<id>" }`
//! * `POST /api/sessions/{id}/fork` -> `201` `{ "session": <SessionInfo> }`
//! * `POST /api/sessions/{id}/clone` -> `201` `{ "session": <SessionInfo> }`
//! * `GET /api/sessions/{id}/tree` -> `200` `[<SessionTreeNode>, ...]`
//! * `GET /api/sessions/{id}/export?format=json|md` -> `200` raw JSON document
//!   (`application/json`) or Markdown (`text/markdown; charset=utf-8`); an
//!   unknown `format` is `400` (`invalid_format`) and an unknown session is
//!   `404` (`session_not_found`).
//!
//! All of these need a [`SessionStore`](porcupine_storage::SessionStore); when
//! the server runs without one (`--no-session`) every route answers `503`
//! with `code: "session_store_unavailable"`.

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use porcupine_core::PorcupineError;
use porcupine_storage::SessionStore;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

use crate::http::AppState;
use crate::routes::error::{ApiError, ApiResult};

/// Session CRUD + tree/export routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/sessions", post(create_session))
        .route(
            "/api/sessions/{id}",
            patch(rename_session).delete(delete_session),
        )
        .route("/api/sessions/{id}/fork", post(fork_session))
        .route("/api/sessions/{id}/clone", post(clone_session))
        .route("/api/sessions/{id}/tree", get(session_tree))
        .route("/api/sessions/{id}/export", get(export_session))
}

/// Borrow the attached store or fail with `503 session_store_unavailable`.
fn require_store(state: &AppState) -> ApiResult<Arc<SessionStore>> {
    state.store.clone().ok_or_else(|| {
        ApiError::unavailable(
            "session_store_unavailable",
            "this server was started without a session store (--no-session)",
        )
    })
}

/// Map a missing-session failure onto `404 session_not_found`.
fn not_found(id: &str) -> ApiError {
    ApiError::not_found("session_not_found", format!("session {id}"))
}

#[derive(Debug, Deserialize)]
struct CreateSessionBody {
    #[serde(default)]
    title: Option<String>,
}

/// `POST /api/sessions`.
///
/// The body is optional: an absent/empty body creates an untitled session.
/// A malformed body is `400 invalid_session_body` (a structured JSON error
/// rather than axum's free-form `422`), which is why the raw bytes are read
/// instead of using the `Json` extractor directly.
async fn create_session(
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let store = require_store(&state)?;
    let parsed: CreateSessionBody = if body.is_empty() {
        CreateSessionBody { title: None }
    } else {
        serde_json::from_slice(&body).map_err(|e| {
            ApiError::bad_request(
                "invalid_session_body",
                format!("expected {{\"title\"? : string}}: {e}"),
            )
        })?
    };
    let title = parsed
        .title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let cfg = &state.config;
    let model = state.runtime.model().full_ref();
    let info = store.create_session(title.as_deref(), &cfg.cwd.to_string_lossy(), Some(&model))?;
    Ok((StatusCode::CREATED, Json(json!({ "session": info }))).into_response())
}

#[derive(Debug, Deserialize)]
struct RenameBody {
    title: String,
}

async fn rename_session(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<RenameBody>,
) -> ApiResult<Json<serde_json::Value>> {
    let store = require_store(&state)?;
    if store.get_session(&id)?.is_none() {
        return Err(not_found(&id));
    }
    let title = body.title.trim().to_string();
    if title.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_title",
            "title must not be empty",
        ));
    }
    store.rename_session(&id, &title)?;
    let session = store.require_session(&id)?;
    Ok(Json(json!({ "session": session })))
}

async fn delete_session(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let store = require_store(&state)?;
    if store.get_session(&id)?.is_none() {
        return Err(not_found(&id));
    }
    store.delete_session(&id)?;
    Ok(Json(json!({ "deleted": true, "id": id })))
}

#[derive(Debug, Default, Deserialize)]
struct ForkBody {
    #[serde(default)]
    at_entry_id: Option<i64>,
    #[serde(default)]
    title: Option<String>,
}

async fn fork_session(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    body: Option<Json<ForkBody>>,
) -> ApiResult<Response> {
    let store = require_store(&state)?;
    if store.get_session(&id)?.is_none() {
        return Err(not_found(&id));
    }
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let title = body
        .title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let info = match store.fork_session(&id, body.at_entry_id, title.as_deref()) {
        Ok(info) => info,
        Err(PorcupineError::Session(msg)) => {
            // e.g. "session <id> has no entries to fork" or a bad entry id
            return Err(ApiError::bad_request("fork_failed", msg));
        }
        Err(e) => return Err(e.into()),
    };
    Ok((StatusCode::CREATED, Json(json!({ "session": info }))).into_response())
}

async fn clone_session(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Response> {
    let store = require_store(&state)?;
    if store.get_session(&id)?.is_none() {
        return Err(not_found(&id));
    }
    let info = store.clone_session(&id)?;
    Ok((StatusCode::CREATED, Json(json!({ "session": info }))).into_response())
}

async fn session_tree(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let store = require_store(&state)?;
    if store.get_session(&id)?.is_none() {
        return Err(not_found(&id));
    }
    let nodes = store.session_tree(&id)?;
    Ok(Json(json!(nodes)))
}

#[derive(Debug, Default, Deserialize)]
struct ExportQuery {
    #[serde(default)]
    format: Option<String>,
}

async fn export_session(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ExportQuery>,
) -> ApiResult<Response> {
    let store = require_store(&state)?;
    let format = query
        .format
        .as_deref()
        .unwrap_or("md")
        .trim()
        .to_ascii_lowercase();
    if !matches!(format.as_str(), "md" | "markdown" | "json") {
        return Err(ApiError::bad_request(
            "invalid_format",
            format!("unsupported export format `{format}` (expected `md` or `json`)"),
        ));
    }
    if store.get_session(&id)?.is_none() {
        return Err(not_found(&id));
    }
    if format == "json" {
        let doc = store.export_session_json(&id)?;
        Ok((
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            doc,
        )
            .into_response())
    } else {
        let doc = store.export_session_markdown(&id)?;
        Ok((
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
            doc,
        )
            .into_response())
    }
}
