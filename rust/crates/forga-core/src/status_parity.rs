//! Success status of changing requests as the Nest controllers answer them (`@Post()` is 201 unless `@HttpCode`).
//!
//! The Rust handlers return `Json` (200) for most routes; the table `route_status.json` is generated from the Nest
//! controllers (every `@Post/@Put/@Patch/@Delete` with its `@HttpCode`) and applied after the handler ran, so clients
//! see the same status with both backends. A route that is not in the table keeps the status of its handler.

use std::collections::HashMap;
use std::sync::OnceLock;

use axum::extract::{MatchedPath, Request};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;

fn table() -> &'static HashMap<String, u16> {
    static TABLE: OnceLock<HashMap<String, u16>> = OnceLock::new();
    TABLE.get_or_init(|| serde_json::from_str(include_str!("route_status.json")).unwrap_or_default())
}

/// `/api/x/{id}/y` and `/api/x/{*rest}` → `/api/x/{}/y`.
fn normalize(path: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in path.chars() {
        match c {
            '{' => {
                depth += 1;
                if depth == 1 {
                    out.push_str("{}");
                }
            }
            '}' => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.trim_end_matches('/').to_string()
}

/// Use as `route_layer(from_fn(apply_nest_status))` so the matched path is known.
pub async fn apply_nest_status(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let matched = request.extensions().get::<MatchedPath>().map(|m| normalize(m.as_str()));
    let mut response = next.run(request).await;
    if !matches!(method, Method::POST | Method::PUT | Method::PATCH | Method::DELETE) {
        return response;
    }
    let Some(matched) = matched else { return response };
    let Some(expected) = table().get(&format!("{method} {matched}")).copied() else {
        return response;
    };
    let actual = response.status().as_u16();
    if actual == expected || !matches!(actual, 200 | 201 | 202 | 204) {
        return response;
    }
    match expected {
        // No content: drop the body the handler produced.
        204 => {
            let mut empty = Response::new(axum::body::Body::empty());
            *empty.status_mut() = StatusCode::NO_CONTENT;
            empty
        }
        200 | 201 | 202 if actual != 204 => {
            if let Ok(status) = StatusCode::from_u16(expected) {
                *response.status_mut() = status;
            }
            response
        }
        _ => response,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_normalized_like_the_table() {
        assert_eq!(normalize("/api/masterdata/stations/{id}"), "/api/masterdata/stations/{}");
        assert_eq!(normalize("/api/core/assets/{key}/"), "/api/core/assets/{}");
        assert_eq!(table().get("POST /api/masterdata/stations"), Some(&201));
    }
}
