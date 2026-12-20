//! Workspace surfaces: memory, projects, tasks, MCP and skills.
//!
//! | Method + path | Response |
//! |---|---|
//! | `GET /api/memory` | `{ user, memory, entries: { user, memory } }` |
//! | `POST /api/memory` | `{ ok, message, user, memory, entries }` |
//! | `GET /api/projects` | `[<ProjectRecord>, ...]` |
//! | `POST /api/projects` | `201` `{ created, changed, record }` |
//! | `DELETE /api/projects/{name}` | `{ removed, record? }` |
//! | `GET /api/tasks` | `[<TaskRecord>, ...]` or `503 tasks_unavailable` |
//! | `POST /api/tasks` | `201` `<TaskRecord>` |
//! | `DELETE /api/tasks/{id}` | `{ cancelled, id }` |
//! | `POST /api/tasks/{id}/run` | `<TaskRun>` `{ at, status, output? }` |
//! | `GET /api/mcp/status` | `{ servers: [{ name, connected, enabled, tool_count, error, tools }] }` |
//! | `POST /api/mcp/reload` | `{ registered, servers }` |
//! | `GET /api/skills` | `{ skills: [{ name, description, path, origin_label }] }` |
//!
//! `POST /api/memory` body: `{ target?: "user"|"memory", action: "append" |
//! "replace" | "clear", content?, old_text?, new_text? }`. `target` defaults to
//! `"memory"`. `append` needs `content`; `replace` needs `old_text` and
//! `new_text`; `clear` needs nothing.
//!
//! `POST /api/projects` body: `{ path, name?, description? }`. `path` is
//! required and canonicalized by the store; a malformed body is `400`.
//!
//! `POST /api/tasks` body: `{ title, prompt, schedule }` where `schedule` is
//! the `TaskSchedule` JSON form (`{"kind":"interval","seconds":60}`,
//! `{"kind":"cron","expr":"*/5 * * * *"}` or
//! `{"kind":"once","at":"2030-01-01T00:00:00Z"}`).

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use porcupine_core::{PorcupineError, Result};
use porcupine_tools::memory::{MemoryStore, MemoryTarget};
use porcupine_tools::projects::ProjectsStore;
use porcupine_tools::tasks::{NewTask, TaskSchedule};
use porcupine_tools::ToolRegistry;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

use crate::bridges::BridgeManager;
use crate::http::AppState;
use crate::routes::error::{ApiError, ApiResult};

/// Memory / projects / tasks / MCP / skills routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/memory", get(get_memory).post(post_memory))
        .route("/api/projects", get(list_projects).post(add_project))
        .route("/api/projects/{name}", delete(remove_project))
        .route("/api/tasks", get(list_tasks).post(create_task))
        .route("/api/tasks/{id}", delete(cancel_task))
        .route("/api/tasks/{id}/run", post(run_task))
        .route("/api/mcp/status", get(mcp_status))
        .route("/api/mcp/reload", post(mcp_reload))
        .route("/api/skills", get(list_skills))
        .route("/api/bridges", get(list_bridges))
        .route("/api/bridges/send", post(bridge_send))
        .route("/api/bridges/poll", post(bridge_poll))
        .route("/api/extensions", get(list_extensions))
}

// ---------------------------------------------------------------------------
// Memory
// ---------------------------------------------------------------------------

fn memory_snapshot(home: &std::path::Path) -> Result<Value> {
    let store = MemoryStore::new(home);
    let user = store.read(MemoryTarget::User)?;
    let memory = store.read(MemoryTarget::Memory)?;
    let user_entries = store.entries(MemoryTarget::User)?.len();
    let memory_entries = store.entries(MemoryTarget::Memory)?.len();
    Ok(json!({
        "user": user,
        "memory": memory,
        "entries": { "user": user_entries, "memory": memory_entries },
    }))
}

async fn get_memory(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(memory_snapshot(&state.config.home_dir)?))
}

#[derive(Debug, Deserialize)]
struct MemoryBody {
    #[serde(default)]
    target: Option<String>,
    action: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    old_text: Option<String>,
    #[serde(default)]
    new_text: Option<String>,
}

async fn post_memory(
    State(state): State<AppState>,
    Json(body): Json<MemoryBody>,
) -> ApiResult<Json<Value>> {
    let target = match body.target.as_deref() {
        Some(raw) => MemoryTarget::parse(raw).ok_or_else(|| {
            ApiError::bad_request(
                "invalid_memory_target",
                format!("`target` must be `user` or `memory`, got `{raw}`"),
            )
        })?,
        None => MemoryTarget::Memory,
    };
    let store = MemoryStore::new(&state.config.home_dir);
    let action = body.action.trim().to_ascii_lowercase();
    let message = match action.as_str() {
        "append" => {
            let content = body.content.unwrap_or_default();
            if content.trim().is_empty() {
                return Err(ApiError::bad_request(
                    "invalid_memory_action",
                    "`content` is required for action `append`",
                ));
            }
            store.append(target, &content)?.message
        }
        "replace" => {
            let old_text = body.old_text.unwrap_or_default();
            let new_text = body.new_text.unwrap_or_default();
            if old_text.trim().is_empty() || new_text.trim().is_empty() {
                return Err(ApiError::bad_request(
                    "invalid_memory_action",
                    "`old_text` and `new_text` are both required for action `replace`",
                ));
            }
            store.replace(target, &old_text, &new_text)?.message
        }
        "clear" => store.clear(target)?.message,
        other => {
            return Err(ApiError::bad_request(
                "invalid_memory_action",
                format!("`action` must be append|replace|clear, got `{other}`"),
            ))
        }
    };
    let snapshot = memory_snapshot(&state.config.home_dir)?;
    Ok(Json(json!({
        "ok": true,
        "message": message,
        "target": target.as_str(),
        "user": snapshot["user"],
        "memory": snapshot["memory"],
        "entries": snapshot["entries"],
    })))
}

// ---------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------

async fn list_projects(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let store = ProjectsStore::new(&state.config.home_dir);
    let records = store.list()?;
    Ok(Json(json!(records)))
}

#[derive(Debug, Deserialize)]
struct ProjectBody {
    path: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

async fn add_project(
    State(state): State<AppState>,
    Json(body): Json<ProjectBody>,
) -> ApiResult<Response> {
    let path = body.path.trim().to_string();
    if path.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_project",
            "`path` is required and must be non-empty",
        ));
    }
    let store = ProjectsStore::new(&state.config.home_dir);
    let outcome = store.add(&path, body.name.as_deref(), body.description.as_deref())?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "created": outcome.created,
            "changed": outcome.changed,
            "record": outcome.record,
        })),
    )
        .into_response())
}

async fn remove_project(
    State(state): State<AppState>,
    AxumPath(name): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    let store = ProjectsStore::new(&state.config.home_dir);
    let removed = store.remove(&name)?;
    Ok(Json(json!({
        "removed": removed.is_some(),
        "record": removed,
    })))
}

// ---------------------------------------------------------------------------
// Tasks
// ---------------------------------------------------------------------------

fn require_tasks(state: &AppState) -> ApiResult<Arc<porcupine_tools::tasks::TaskScheduler>> {
    state
        .tasks
        .clone()
        .ok_or_else(|| ApiError::unavailable("tasks_unavailable", "task scheduler not running"))
}

async fn list_tasks(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let scheduler = require_tasks(&state)?;
    Ok(Json(json!(scheduler.list())))
}

#[derive(Debug, Deserialize)]
struct CreateTaskBody {
    title: String,
    #[serde(default)]
    prompt: String,
    /// The `TaskSchedule` JSON form. Kept optional at the serde layer so a
    /// missing schedule is reported as `400 invalid_schedule` rather than
    /// axum's bare `422`.
    #[serde(default)]
    schedule: Option<Value>,
}

async fn create_task(
    State(state): State<AppState>,
    Json(body): Json<CreateTaskBody>,
) -> ApiResult<Response> {
    let scheduler = require_tasks(&state)?;
    let raw = body.schedule.clone().ok_or_else(|| {
        ApiError::bad_request(
            "invalid_schedule",
            "`schedule` is required: {\"kind\":\"interval\",\"seconds\":N} | {\"kind\":\"cron\",\"expr\":\"...\"} | {\"kind\":\"once\",\"at\":\"<rfc3339>\"}",
        )
    })?;
    let schedule: TaskSchedule = serde_json::from_value(raw).map_err(|e| {
        ApiError::bad_request(
            "invalid_schedule",
            format!("unsupported `schedule` (expected interval | cron | once): {e}"),
        )
    })?;
    let record = scheduler
        .create(NewTask::new(body.title, body.prompt, schedule))
        .map_err(task_error)?;
    Ok((StatusCode::CREATED, Json(json!(record))).into_response())
}

/// Map task-store validation failures (empty title, zero interval, bad cron)
/// onto `400 invalid_task` while leaving unexpected errors at their default.
fn task_error(err: PorcupineError) -> ApiError {
    match err {
        PorcupineError::Tool { .. } | PorcupineError::ToolArgs { .. } => {
            ApiError::bad_request("invalid_task", err.to_string())
        }
        other => other.into(),
    }
}

async fn cancel_task(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    let scheduler = require_tasks(&state)?;
    let cancelled = scheduler.cancel(&id);
    Ok(Json(json!({ "cancelled": cancelled, "id": id })))
}

async fn run_task(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    let scheduler = require_tasks(&state)?;
    if scheduler.get(&id).is_none() {
        return Err(ApiError::not_found(
            "task_not_found",
            format!("unknown task id `{id}`"),
        ));
    }
    let run = scheduler.run_now(&id).await.map_err(task_error)?;
    Ok(Json(
        serde_json::to_value(&run).unwrap_or_else(|_| json!({})),
    ))
}

// ---------------------------------------------------------------------------
// MCP
// ---------------------------------------------------------------------------

async fn mcp_status(State(state): State<AppState>) -> Json<Value> {
    let servers: Vec<Value> = match &state.mcp {
        Some(mcp) => {
            let guard = mcp.lock().await;
            guard
                .statuses()
                .into_iter()
                .map(|s| {
                    json!({
                        "name": s.name,
                        "connected": s.connected,
                        "enabled": s.enabled,
                        "tool_count": s.tool_count,
                        "error": s.error,
                        "tools": s.tools,
                    })
                })
                .collect()
        }
        None => Vec::new(),
    };
    Json(json!({ "servers": servers, "count": servers.len() }))
}

async fn mcp_reload(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let Some(mcp) = state.mcp.clone() else {
        return Ok(Json(json!({ "registered": 0, "servers": [] })));
    };
    let mut guard = mcp.lock().await;
    let mut registry = ToolRegistry::core();
    let registered = guard.reload(&mut registry).await;
    // Hot-swap the live runtime registry so reloaded MCP tools are callable
    // immediately (no process restart required).
    let live_tools = guard.tools();
    let servers: Vec<Value> = guard
        .statuses()
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "connected": s.connected,
                "enabled": s.enabled,
                "tool_count": s.tool_count,
                "error": s.error,
                "tools": s.tools,
            })
        })
        .collect();
    drop(guard);
    if state.runtime.registry().deferred_count() > 0 {
        state.runtime.register_deferred_tools(&live_tools);
    } else {
        state.runtime.register_tools(&live_tools);
    }
    Ok(Json(json!({
        "registered": registered,
        "hot_swapped": live_tools.len(),
        "servers": servers,
        "count": servers.len(),
    })))
}

// ---------------------------------------------------------------------------
// Skills
// ---------------------------------------------------------------------------

async fn list_skills(State(state): State<AppState>) -> Json<Value> {
    let resources = state.runtime.resources();
    let skills: Vec<Value> = resources
        .skills
        .iter()
        .map(|s| {
            json!({
                "name": s.name,
                "description": s.description,
                "path": s.path.to_string_lossy(),
                "origin_label": s.origin.label(),
            })
        })
        .collect();
    Json(json!({ "skills": skills, "count": skills.len() }))
}

// ---------------------------------------------------------------------------
// Bridges
// ---------------------------------------------------------------------------

async fn list_bridges(State(state): State<AppState>) -> Json<Value> {
    let manager = BridgeManager::from_config(&state.config.bridges);
    let bridges: Vec<Value> = manager
        .statuses()
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "configured": s.configured,
                "active": s.active,
                "detail": s.detail,
                "allow": manager.allowlist_for(&s.name),
            })
        })
        .collect();
    Json(json!({
        "enabled": manager.enabled(),
        "bridges": bridges,
        "count": bridges.len(),
    }))
}

#[derive(Debug, Deserialize)]
struct BridgeSendBody {
    bridge: String,
    target: String,
    text: String,
}

async fn bridge_send(
    State(state): State<AppState>,
    Json(body): Json<BridgeSendBody>,
) -> ApiResult<Json<Value>> {
    let manager = BridgeManager::from_config(&state.config.bridges);
    let ack = manager.send(&body.bridge, &body.target, &body.text).await?;
    Ok(Json(
        json!({ "ok": true, "bridge": body.bridge, "ack": ack }),
    ))
}

#[derive(Debug, Deserialize)]
struct BridgePollBody {
    bridge: String,
}

async fn bridge_poll(
    State(state): State<AppState>,
    Json(body): Json<BridgePollBody>,
) -> ApiResult<Json<Value>> {
    let manager = BridgeManager::from_config(&state.config.bridges);
    let messages = manager.poll(&body.bridge).await?;
    Ok(Json(json!({
        "bridge": body.bridge,
        "messages": messages,
        "count": messages.len(),
    })))
}

// ---------------------------------------------------------------------------
// Extensions
// ---------------------------------------------------------------------------

async fn list_extensions(State(state): State<AppState>) -> Json<Value> {
    let manager = porcupine_agent::extensions::ExtensionManager::load_all(
        &state.config,
        &state.config.home_dir,
        &state.config.cwd,
    );
    let extensions: Vec<Value> = manager
        .list()
        .into_iter()
        .map(|ext| {
            json!({
                "name": ext.name,
                "version": ext.version,
                "description": ext.description,
                "path": ext.path.to_string_lossy(),
                "tools": ext.tools,
                "hooks": ext.hooks,
                "commands": ext.commands,
            })
        })
        .collect();
    Json(json!({
        "enabled": !manager.is_disabled(),
        "extensions": extensions,
        "errors": manager.errors(),
        "count": extensions.len(),
    }))
}
