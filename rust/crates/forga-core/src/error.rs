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
