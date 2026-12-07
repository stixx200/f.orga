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
        // A plain "not found" has no code in Nest: `NotFoundException()` answers `{ message, statusCode }`.
        if self.status == StatusCode::NOT_FOUND && self.body.code == "not_found" {
            return (self.status, Json(json!({ "message": "Not Found", "statusCode": 404 }))).into_response();
        }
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

/// Axum answers a body that is not valid for its `Json<T>` with plain text (`422`/`400`/`415`). Nest answers
/// `400 validation.failed` with the issues, so the shell shows the same error for both backends. A missing field
/// becomes the Zod issue `invalid_type` for that path.
pub async fn map_json_rejections(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let response = next.run(request).await;
    let status = response.status();
    let is_text = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/plain"));
    if !is_text || !matches!(status.as_u16(), 400 | 415 | 422) {
        return response;
    }
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 64 * 1024).await else {
        return Response::from_parts(parts, axum::body::Body::empty());
    };
    let text = String::from_utf8_lossy(&bytes).to_string();
    let from_axum = text.contains("Failed to deserialize") || text.contains("Failed to parse the request body") || text.contains("Content-Type: application/json") || text.contains("missing field");
    if !from_axum {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    }
    let mut issues = Vec::new();
    if let Some(start) = text.find("missing field `") {
        let rest = &text[start + "missing field `".len()..];
        if let Some(end) = rest.find('`') {
            issues.push(json!({
                "path": rest[..end],
                "code": "invalid_type",
                "message": "Invalid input: expected string, received undefined",
            }));
        }
    }
    validation_failed(json!(issues)).into_response()
}

/// A read that falls back to an empty result must not hide a broken query: log it.
pub fn log_default<T: Default, E: std::fmt::Display>(error: E) -> T {
    tracing::error!(%error, "query failed, falling back to an empty result");
    T::default()
}
