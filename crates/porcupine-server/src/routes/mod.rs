//! HTTP/SSE API route modules (populated by @server-api).
//!
//! Contract: `pub fn router() -> axum::Router<AppState>` returning every
//! `/api/*` route added in P2B; `http.rs` merges it into the main router.
//!
//! # Route table
//!
//! ## Sessions (`sessions.rs`)
//! | Method | Path | Response |
//! |---|---|---|
//! | `POST` | `/api/sessions` | `201` `{ "session": SessionInfo }` |
//! | `PATCH` | `/api/sessions/{id}` | `200` `{ "session": SessionInfo }` |
//! | `DELETE` | `/api/sessions/{id}` | `200` `{ "deleted": true, "id": "..." }` |
//! | `POST` | `/api/sessions/{id}/fork` | `201` `{ "session": SessionInfo }` |
//! | `POST` | `/api/sessions/{id}/clone` | `201` `{ "session": SessionInfo }` |
//! | `GET` | `/api/sessions/{id}/tree` | `200` `[SessionTreeNode, ...]` |
//! | `GET` | `/api/sessions/{id}/export?format=json\|md` | `200` raw document |
//!
//! ## Turns (`turns.rs`)
//! | Method | Path | Response |
//! |---|---|---|
//! | `POST` | `/api/sessions/{id}/messages` | `200` SSE stream + `event: done` |
//! | `POST` | `/api/sessions/{id}/abort` | `202` `{ "status": "aborting" }` |
//! | `POST` | `/api/sessions/{id}/compact` | `200` `{ tokens_before, tokens_after, pruned_entries, strong }` |
//!
//! ## Models / settings / providers (`models.rs`)
//! | Method | Path | Response |
//! |---|---|---|
//! | `GET` | `/api/models` | `200` `{ "models": [...], "count": N }` |
//! | `POST` | `/api/models/refresh` | `200` `{ "refreshed": N, "count": M }` (or `502`) |
//! | `GET` | `/api/settings` | `200` `Config` JSON |
//! | `PATCH` | `/api/settings` | `200` updated `Config` JSON |
//! | `GET` | `/api/providers` | `200` `{ "providers": [...] }` (no secrets) |
//!
//! ## Workspace (`workspace.rs`)
//! | Method | Path | Response |
//! |---|---|---|
//! | `GET` | `/api/memory` | `200` `{ user, memory, entries }` |
//! | `POST` | `/api/memory` | `200` `{ ok: true, message, user, memory, entries }` |
//! | `GET` | `/api/projects` | `200` `[ProjectRecord, ...]` |
//! | `POST` | `/api/projects` | `201` `{ created, changed, record }` |
//! | `DELETE` | `/api/projects/{name}` | `200` `{ removed, record }` |
//! | `GET` | `/api/tasks` | `200` `[TaskRecord, ...]` or `503 tasks_unavailable` |
//! | `POST` | `/api/tasks` | `201` `TaskRecord` |
//! | `DELETE` | `/api/tasks/{id}` | `200` `{ cancelled, id }` |
//! | `POST` | `/api/tasks/{id}/run` | `200` `TaskRun` |
//! | `GET` | `/api/mcp/status` | `200` `{ servers, count }` |
//! | `POST` | `/api/mcp/reload` | `200` `{ registered, servers, count }` |
//! | `GET` | `/api/skills` | `200` `{ skills, count }` |
//!
//! # Error shape
//!
//! Every error body is `{ "error": "<message>", "code": "<stable tag>" }`
//! (see [`error`]). Statuses: `400` for caller-supplied invalid values
//! (`invalid_settings`, `invalid_schedule`, `invalid_title`,
//! `invalid_message`), `404` for unknown ids (`session_not_found`,
//! `task_not_found`), `409` for state conflicts (`session_not_attached`),
//! `424` for a missing credential (`missing_credential`), `502` for upstream
//! failures (`provider`, `catalog_refresh_failed`) and `503` when a subsystem is
//! not running (`tasks_unavailable`, `session_store_unavailable`).
//!
//! # SSE contract
//!
//! `POST /api/sessions/{id}/messages` opens a `text/event-stream` whose frames
//! are `event: agent` carrying one `AgentEvent` JSON each (a lagged broadcast is
//! reported as `{"type":"lagged","skipped":N}`), terminated by exactly one
//! `event: done` whose data is
//! `{ "status": "ok"|"error"|"cancelled", "text": "...", "stop_reason": "...", "session_id": "..." }`.

pub mod error;
pub mod models;
pub mod sessions;
pub mod turns;
pub mod workspace;

use axum::Router;

use crate::http::AppState;

/// All P2B `/api/*` routes (sessions CRUD, turns/SSE, models, settings,
/// providers, memory, projects, tasks, MCP, skills).
pub fn router() -> Router<AppState> {
    Router::new()
        .merge(sessions::router())
        .merge(turns::router())
        .merge(models::router())
        .merge(workspace::router())
}
