//! The `{ data, error }` response envelope used by every handler in the Bun
//! server, reproduced exactly so the `ezbase-ts` SDK and the admin UI cannot
//! tell the two servers apart.
//!
//! The original handlers are inconsistent about status codes on purpose --
//! some failures return 500, some 401, and a few return 200 with a non-null
//! `error`. That inconsistency is part of the contract, so `ApiError` carries
//! its status explicitly rather than deriving one.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self { status, message: message.into() }
    }

    /// `return c.json({...}, 500)` -- the default failure shape.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message)
    }

    /// `return c.json({...}, 401)` -- what the auth routes use for everything,
    /// including validation failures.
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message)
    }

    /// Several original handlers return HTTP 200 with a populated `error`
    /// field (see `admin_ui.get("/settings")` and `records.get("/count")`).
    /// Preserved verbatim: clients branch on `error`, not on status.
    pub fn soft(message: impl Into<String>) -> Self {
        Self::new(StatusCode::OK, message)
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ApiError {}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "data": null, "error": self.message }))).into_response()
    }
}

/// Successful envelope: `{ data: <payload>, error: null }`.
pub struct ApiOk<T: Serialize>(pub T);

impl<T: Serialize> IntoResponse for ApiOk<T> {
    fn into_response(self) -> Response {
        match serde_json::to_value(&self.0) {
            Ok(value) => Json(json!({ "data": value, "error": Value::Null })).into_response(),
            Err(err) => ApiError::internal(err.to_string()).into_response(),
        }
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

/// Shorthand for the common `Ok(ApiOk(x))` return.
pub fn ok<T: Serialize>(data: T) -> ApiResult<ApiOk<T>> {
    Ok(ApiOk(data))
}

// ---------------------------------------------------------------------------
// Conversions from the lower layers.
// ---------------------------------------------------------------------------

impl From<crate::store::StoreError> for ApiError {
    fn from(err: crate::store::StoreError) -> Self {
        use crate::store::StoreError;
        match err {
            StoreError::NotFound { .. } => ApiError::not_found("Not found"),
            StoreError::Conflict { .. } => ApiError::new(
                StatusCode::CONFLICT,
                "Document update conflict; the record was modified concurrently",
            ),
            StoreError::UniqueViolation { field, .. } => {
                ApiError::bad_request(format!("Duplicate value for unique field `{field}`"))
            }
            StoreError::InvalidCollectionName(name) => {
                ApiError::bad_request(format!("Invalid collection name: {name}"))
            }
            other => ApiError::internal(other.to_string()),
        }
    }
}

impl From<crate::query::QueryError> for ApiError {
    fn from(err: crate::query::QueryError) -> Self {
        ApiError::bad_request(err.to_string())
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(err: serde_json::Error) -> Self {
        ApiError::bad_request(err.to_string())
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        ApiError::internal(err.to_string())
    }
}
