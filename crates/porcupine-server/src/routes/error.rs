//! Shared error/response helpers for the P2B `/api/*` route modules.
//!
//! Every error response is JSON shaped `{ "error": <message>, "code": <tag> }`
//! so clients can branch on a stable machine-readable `code` without parsing
//! prose. The mapping from [`PorcupineError`] to an HTTP status mirrors the one
//! already used by the Phase-0 handlers in `http.rs`, extended with the extra
//! cases the new routes need (`Config` -> 400, `Session` -> 400, ...).

use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use porcupine_core::PorcupineError;
use serde_json::json;

/// Structured HTTP error carrying a status, a message and a stable code.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
    pub code: String,
}

impl ApiError {
    /// Build an error from an explicit status / code / message triple.
    pub fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            code: code.into(),
        }
    }

    /// `400 Bad Request` with an explicit code.
    pub fn bad_request(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    /// `404 Not Found` with an explicit code.
    pub fn not_found(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, code, message)
    }

    /// `409 Conflict` with an explicit code.
    pub fn conflict(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    /// `424 Failed Dependency` — used for "a precondition such as a credential
    /// is missing" so the client knows to run a login flow.
    pub fn failed_dependency(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::FAILED_DEPENDENCY, code, message)
    }

    /// `503 Service Unavailable` with an explicit code.
    pub fn unavailable(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, code, message)
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for ApiError {}

/// Map a [`PorcupineError`] onto an HTTP status.
pub fn status_for(err: &PorcupineError) -> StatusCode {
    match err {
        // Client-supplied values (ids, titles, positions) are validated by the
        // store, so these failures are the caller's fault.
        PorcupineError::Config(_) => StatusCode::BAD_REQUEST,
        PorcupineError::Session(_) => StatusCode::BAD_REQUEST,
        PorcupineError::ToolArgs { .. } => StatusCode::BAD_REQUEST,
        PorcupineError::Json(_) => StatusCode::BAD_REQUEST,
        PorcupineError::NotFound(_) => StatusCode::NOT_FOUND,
        PorcupineError::ToolNotFound(_) => StatusCode::NOT_FOUND,
        PorcupineError::Auth(_) | PorcupineError::ApprovalDenied(_) => StatusCode::FORBIDDEN,
        PorcupineError::Provider { .. } => StatusCode::BAD_GATEWAY,
        PorcupineError::Timeout(_) => StatusCode::GATEWAY_TIMEOUT,
        PorcupineError::Cancelled => StatusCode::REQUEST_TIMEOUT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

impl From<PorcupineError> for ApiError {
    fn from(err: PorcupineError) -> Self {
        Self {
            status: status_for(&err),
            code: err.code().to_string(),
            message: err.to_string(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({ "error": self.message, "code": self.code })),
        )
            .into_response()
    }
}

/// Crate-local result alias for route handlers.
pub type ApiResult<T> = std::result::Result<T, ApiError>;
