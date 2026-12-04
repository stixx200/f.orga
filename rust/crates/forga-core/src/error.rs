use std::fmt;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use forga_contracts::ApiError;
use serde_json::json;

pub type ApiResult<T> = Result<T, ForgaError>;

#[derive(Debug)]
pub struct ForgaError {
    pub status: StatusCode,
    pub body: ApiError,
}

impl fmt::Display for ForgaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.body.code, self.status)
    }
}

impl std::error::Error for ForgaError {}

impl ForgaError {
    pub fn new(status: StatusCode, code: impl Into<String>) -> Self {
        Self {
            status,
            body: ApiError {
                code: code.into(),
                params: None,
                permissions: None,
                enrolled: None,
                issues: None,
            },
        }
    }

    /// Extra fields sent next to `code` (object), e.g. `json!({ "number": "AH-1" })`.
    pub fn with_params(mut self, params: serde_json::Value) -> Self {
        self.body.params = Some(params);
        self
    }

    pub fn bad_request(code: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code)
    }

    pub fn conflict(code: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code)
    }

    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found")
    }

    pub fn with_enrolled(mut self, enrolled: bool) -> Self {
        self.body.enrolled = Some(enrolled);
        self
    }
}

impl IntoResponse for ForgaError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

impl From<sqlx::Error> for ForgaError {
    fn from(err: sqlx::Error) -> Self {
        tracing::error!(?err, "database error");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error")
    }
}

impl From<anyhow::Error> for ForgaError {
    fn from(err: anyhow::Error) -> Self {
        tracing::error!(error = %err, "internal error");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error")
    }
}

pub fn validation_failed(issues: serde_json::Value) -> ForgaError {
    ForgaError {
        status: StatusCode::BAD_REQUEST,
        body: ApiError {
            code: "validation.failed".into(),
            params: None,
            permissions: None,
            enrolled: None,
            issues: Some(issues),
        },
    }
}

pub fn missing_field(path: &str) -> ForgaError {
    validation_failed(json!([{ "path": path, "code": "invalid_type", "message": "required" }]))
}
