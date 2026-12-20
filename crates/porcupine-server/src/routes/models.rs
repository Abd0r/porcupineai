//! Model catalog, settings and provider-auth status routes.
//!
//! * `GET /api/models` -> `{ "models": [{ id, name, provider, context_window }],
//!   "count": N }`
//! * `POST /api/models/refresh` -> `{ "refreshed": <usize>, "count": <models
//!   now> }`; a failed live fetch is `502` with `code: "catalog_refresh_failed"`.
//! * `GET /api/settings` -> the effective [`Config`] as JSON
//! * `PATCH /api/settings` -> validated partial update, persisted to
//!   `<home>/settings.json`, returns the updated config. Unknown fields are
//!   ignored.
//! * `GET /api/providers` -> `{ "providers": [{ provider, configured, source,
//!   supports_oauth, display_name, env_var }] }` and never a secret.
//!
//! `Config` holds no secrets (credentials live in `auth.json`), so serializing
//! it whole is safe. Provider status rows come from
//! `porcupine_auth::login_flow::list_provider_statuses_for_home`, which only
//! ever reports booleans, labels and env-var *names*.

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use porcupine_ai::ModelCatalog;
use porcupine_core::{Config, HudMode, InteractionMode, ThinkingLevel};
use serde_json::{json, Value};

use crate::http::AppState;
use crate::routes::error::{ApiError, ApiResult};

/// Models, settings and provider-status routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/models", get(list_models))
        .route("/api/models/refresh", post(refresh_models))
        .route("/api/settings", get(get_settings).patch(patch_settings))
        .route("/api/providers", get(list_providers))
}

/// Load the catalog from disk (honouring `model_catalog_dir` + the home cache),
/// falling back to the in-memory snapshot when the disk load fails.
fn load_catalog(state: &AppState) -> ModelCatalog {
    let cfg = &state.config;
    ModelCatalog::load_with_cache(
        cfg.model_catalog_dir.as_deref(),
        Some(&cfg.home_dir.join("catalog")),
    )
    .unwrap_or_else(|_| (*state.catalog).clone())
}

async fn list_models(State(state): State<AppState>) -> Json<Value> {
    let catalog = load_catalog(&state);
    let models: Vec<Value> = catalog
        .models()
        .into_iter()
        .map(|m| {
            json!({
                "id": m.id,
                "name": m.name,
                "provider": m.provider.as_str(),
                "context_window": m.context_window,
            })
        })
        .collect();
    let count = models.len();
    Json(json!({ "models": models, "count": count }))
}

async fn refresh_models(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let cache_dir = state.config.home_dir.join("catalog");
    let refreshed = ModelCatalog::refresh_live(&cache_dir).await.map_err(|e| {
        ApiError::new(
            axum::http::StatusCode::BAD_GATEWAY,
            "catalog_refresh_failed",
            format!("model catalog refresh failed: {e}"),
        )
    })?;
    let catalog = load_catalog(&state);
    Ok(Json(json!({
        "refreshed": refreshed,
        "count": catalog.len(),
    })))
}

/// Serialize `Config` for HTTP clients with bridge tokens and MCP headers/env redacted.
fn redacted_settings_json(cfg: &Config) -> Value {
    let mut val = serde_json::to_value(cfg).unwrap_or_else(|_| json!({}));
    if let Some(bridges) = val.get_mut("bridges").and_then(Value::as_object_mut) {
        for b in bridges.values_mut() {
            if let Some(obj) = b.as_object_mut() {
                if let Some(tok) = obj.get_mut("token") {
                    if tok.as_str().is_some_and(|s| !s.is_empty()) {
                        *tok = Value::String("***".to_string());
                    }
                }
            }
        }
    }
    if let Some(servers) = val.get_mut("mcp_servers").and_then(Value::as_array_mut) {
        for srv in servers {
            if let Some(transport) = srv.get_mut("transport").and_then(Value::as_object_mut) {
                for key in ["headers", "env"] {
                    if let Some(map) = transport.get_mut(key).and_then(Value::as_object_mut) {
                        for v in map.values_mut() {
                            if v.as_str().is_some_and(|s| !s.is_empty()) {
                                *v = Value::String("***".to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    val
}

async fn get_settings(State(state): State<AppState>) -> Json<Value> {
    let cfg = Config::load(&state.config.home_dir).unwrap_or_else(|_| (*state.config).clone());
    Json(redacted_settings_json(&cfg))
}

#[derive(Debug, Default)]
struct SettingsPatch {
    theme: Option<Option<String>>,
    hud_mode: Option<HudMode>,
    mode: Option<InteractionMode>,
    thinking_level: Option<ThinkingLevel>,
    sandbox: Option<bool>,
    collapse_thinking: Option<bool>,
    scoped_models: Option<Vec<String>>,
    default_provider: Option<Option<String>>,
    default_model: Option<Option<String>>,
    temperature: Option<Option<f32>>,
    max_tokens: Option<Option<u64>>,
}

/// Parse a JSON object into a [`SettingsPatch`], validating every *present*
/// key. Unknown keys are ignored (documented behaviour); a key with the wrong
/// type or an out-of-range value is `400 invalid_settings`.
fn parse_patch(body: &Value) -> ApiResult<SettingsPatch> {
    let obj = body.as_object().ok_or_else(|| {
        ApiError::bad_request("invalid_settings", "settings patch must be a JSON object")
    })?;
    let mut patch = SettingsPatch::default();

    if let Some(v) = obj.get("theme") {
        patch.theme = Some(match v {
            Value::Null => None,
            Value::String(s) => {
                let s = s.trim().to_string();
                if s.is_empty() {
                    None
                } else {
                    Some(s)
                }
            }
            other => {
                return Err(ApiError::bad_request(
                    "invalid_settings",
                    format!("`theme` must be a string or null, got {other}"),
                ))
            }
        });
    }

    if let Some(v) = obj.get("hud_mode") {
        let raw = as_string(v, "hud_mode")?;
        patch.hud_mode = Some(HudMode::parse(&raw).ok_or_else(|| {
            ApiError::bad_request(
                "invalid_settings",
                format!("`hud_mode` must be cockpit|compact|minimal, got `{raw}`"),
            )
        })?);
    }

    if let Some(v) = obj.get("mode") {
        let raw = as_string(v, "mode")?;
        patch.mode = Some(InteractionMode::parse(&raw).ok_or_else(|| {
            ApiError::bad_request(
                "invalid_settings",
                format!("`mode` must be ask|normal|auto, got `{raw}`"),
            )
        })?);
    }

    if let Some(v) = obj.get("thinking_level") {
        let raw = as_string(v, "thinking_level")?;
        patch.thinking_level = Some(ThinkingLevel::parse(&raw).ok_or_else(|| {
            ApiError::bad_request(
                "invalid_settings",
                format!(
                    "`thinking_level` must be off|minimal|low|medium|high|xhigh|max, got `{raw}`"
                ),
            )
        })?);
    }

    if let Some(v) = obj.get("sandbox") {
        patch.sandbox = Some(as_bool(v, "sandbox")?);
    }

    if let Some(v) = obj.get("collapse_thinking") {
        patch.collapse_thinking = Some(as_bool(v, "collapse_thinking")?);
    }

    if let Some(v) = obj.get("scoped_models") {
        patch.scoped_models = Some(as_string_list(v, "scoped_models")?);
    }

    if let Some(v) = obj.get("default_provider") {
        patch.default_provider = Some(as_optional_string(v, "default_provider")?);
    }

    if let Some(v) = obj.get("default_model") {
        patch.default_model = Some(as_optional_string(v, "default_model")?);
    }

    if let Some(v) = obj.get("temperature") {
        patch.temperature = Some(match v {
            Value::Null => None,
            _ => {
                let n = v.as_f64().ok_or_else(|| {
                    ApiError::bad_request(
                        "invalid_settings",
                        format!("`temperature` must be a number or null, got {v}"),
                    )
                })?;
                if !(0.0..=2.0).contains(&n) {
                    return Err(ApiError::bad_request(
                        "invalid_settings",
                        format!("`temperature` must be between 0 and 2, got {n}"),
                    ));
                }
                Some(n as f32)
            }
        });
    }

    if let Some(v) = obj.get("max_tokens") {
        patch.max_tokens = Some(match v {
            Value::Null => None,
            _ => {
                let n = v.as_u64().ok_or_else(|| {
                    ApiError::bad_request(
                        "invalid_settings",
                        format!("`max_tokens` must be a non-negative integer or null, got {v}"),
                    )
                })?;
                if n == 0 {
                    return Err(ApiError::bad_request(
                        "invalid_settings",
                        "`max_tokens` must be >= 1",
                    ));
                }
                Some(n)
            }
        });
    }

    Ok(patch)
}

fn as_string(v: &Value, field: &str) -> ApiResult<String> {
    v.as_str().map(str::to_string).ok_or_else(|| {
        ApiError::bad_request(
            "invalid_settings",
            format!("`{field}` must be a string, got {v}"),
        )
    })
}

fn as_optional_string(v: &Value, field: &str) -> ApiResult<Option<String>> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) => {
            let s = s.trim().to_string();
            Ok(if s.is_empty() { None } else { Some(s) })
        }
        other => Err(ApiError::bad_request(
            "invalid_settings",
            format!("`{field}` must be a string or null, got {other}"),
        )),
    }
}

fn as_bool(v: &Value, field: &str) -> ApiResult<bool> {
    v.as_bool().ok_or_else(|| {
        ApiError::bad_request(
            "invalid_settings",
            format!("`{field}` must be a boolean, got {v}"),
        )
    })
}

fn as_string_list(v: &Value, field: &str) -> ApiResult<Vec<String>> {
    let arr = v.as_array().ok_or_else(|| {
        ApiError::bad_request(
            "invalid_settings",
            format!("`{field}` must be an array of strings, got {v}"),
        )
    })?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item.as_str().ok_or_else(|| {
            ApiError::bad_request(
                "invalid_settings",
                format!("`{field}` must be an array of strings, got {item}"),
            )
        })?;
        let s = s.trim();
        if !s.is_empty() {
            out.push(s.to_string());
        }
    }
    Ok(out)
}

async fn patch_settings(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let patch = parse_patch(&body)?;
    let mut cfg = Config::load(&state.config.home_dir).unwrap_or_else(|_| (*state.config).clone());

    if let Some(theme) = patch.theme {
        cfg.theme = theme;
    }
    if let Some(hud_mode) = patch.hud_mode {
        cfg.hud_mode = hud_mode;
    }
    if let Some(mode) = patch.mode {
        cfg.mode = mode;
        state.runtime.set_mode(mode);
    }
    if let Some(thinking_level) = patch.thinking_level {
        cfg.thinking_level = thinking_level;
        let clamped = state.runtime.model().clamp_thinking_level(thinking_level);
        state.runtime.set_thinking_level(clamped);
    }
    if let Some(sandbox) = patch.sandbox {
        cfg.sandbox = sandbox;
    }
    if let Some(collapse_thinking) = patch.collapse_thinking {
        cfg.collapse_thinking = collapse_thinking;
    }
    if let Some(scoped_models) = patch.scoped_models {
        cfg.scoped_models = scoped_models;
    }
    if let Some(default_provider) = patch.default_provider {
        cfg.default_provider = default_provider;
    }
    if let Some(default_model) = patch.default_model {
        cfg.default_model = default_model;
    }
    if let Some(temperature) = patch.temperature {
        cfg.temperature = temperature;
    }
    if let Some(max_tokens) = patch.max_tokens {
        cfg.max_tokens = max_tokens;
    }

    cfg.save()?;
    Ok(Json(redacted_settings_json(&cfg)))
}

async fn list_providers(State(state): State<AppState>) -> Json<Value> {
    let catalog = load_catalog(&state);
    let mut providers = catalog.providers();
    for id in porcupine_auth::providers::oauth_provider_ids() {
        if !providers.iter().any(|p| p == &id) {
            providers.push(id);
        }
    }
    let statuses = porcupine_auth::login_flow::list_provider_statuses_for_home(
        &state.config.home_dir,
        &providers,
    )
    .await;
    let rows: Vec<Value> = statuses.iter().map(|s| s.to_json()).collect();
    Json(json!({ "providers": rows, "count": rows.len() }))
}
