//! What Nest does around the API (`apps/server`: `ServeStaticModule`, `securityHeaders`, plugin frontends):
//! the built frontends from `FORGA_WEB_DIR` (`shell` at `/`, `modules/<id>` at `/modules/<id>/`), the security headers
//! on every response and the answer for unknown routes. Without `FORGA_WEB_DIR` only the API is served (development:
//! the Vite server of the shell does the rest).

use std::path::PathBuf;

use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::json;
use tower::ServiceExt;
use tower_http::services::{ServeDir, ServeFile};

/// Content Security Policy of the shell, the module frontends and the API documentation (Nest `CONTENT_SECURITY_POLICY`).
const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
img-src 'self' data: blob:; font-src 'self' data:; connect-src 'self'; media-src 'self' blob:; worker-src 'self' blob:; \
object-src 'none'; base-uri 'self'; frame-ancestors 'none'";

/// Camera and NFC only for f.orga itself (Nest `PERMISSIONS_POLICY`).
const PERMISSIONS_POLICY: &str = "camera=(self), nfc=(self), microphone=(), geolocation=(), payment=(), usb=(), display-capture=()";

/// Security headers on every response; a response that sets its own, stricter CSP (attachments, assets) keeps it.
/// HSTS only for requests that came over HTTPS through a trusted proxy (`FORGA_TRUST_PROXY`).
pub async fn security_headers(request: Request, next: Next) -> Response {
    let secure = std::env::var("FORGA_TRUST_PROXY").map(|v| !v.is_empty()).unwrap_or(false)
        && request
            .headers()
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(',').next().map(str::trim) == Some("https"));
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    if !headers.contains_key("content-security-policy") {
        headers.insert("content-security-policy", HeaderValue::from_static(CONTENT_SECURITY_POLICY));
    }
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    headers.insert("referrer-policy", HeaderValue::from_static("same-origin"));
    headers.insert("permissions-policy", HeaderValue::from_static(PERMISSIONS_POLICY));
    headers.insert("cross-origin-opener-policy", HeaderValue::from_static("same-origin"));
    if secure {
        headers.insert("strict-transport-security", HeaderValue::from_static("max-age=63072000; includeSubDomains"));
    }
    response
}

/// Express' answer for a route that does not exist: `{ message: "Cannot GET /x", error: "Not Found", statusCode: 404 }`.
fn cannot(method: &Method, path: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "message": format!("Cannot {method} {path}"), "error": "Not Found", "statusCode": 404 })),
    )
        .into_response()
}

/// The fallback of the application: unknown API routes (and known paths with another method) answer like Nest;
/// everything else comes from the built frontends, the shell with `index.html` for client-side routes.
pub fn fallback(web_dir: Option<PathBuf>) -> Router {
    Router::new().fallback(move |request: Request| {
        let web_dir = web_dir.clone();
        async move {
            let path = request.uri().path().to_string();
            let method = request.method().clone();
            let Some(web_dir) = web_dir else { return cannot(&method, &path) };
            if path.starts_with("/api/") || path == "/api" {
                return cannot(&method, &path);
            }
            if method != Method::GET && method != Method::HEAD {
                return cannot(&method, &path);
            }
            // `/modules/<id>/…`: the files of the module frontends, no client-side fallback.
            if let Some(rest) = path.strip_prefix("/modules/") {
                let mut request = request;
                let uri = format!("/{rest}{}", request.uri().query().map(|q| format!("?{q}")).unwrap_or_default());
                if let Ok(uri) = uri.parse() {
                    *request.uri_mut() = uri;
                }
                return match ServeDir::new(web_dir.join("modules")).oneshot(request).await {
                    Ok(response) if response.status() != StatusCode::NOT_FOUND => response.map(axum::body::Body::new),
                    _ => (StatusCode::NOT_FOUND, "Not Found").into_response(),
                };
            }
            let shell = web_dir.join("shell");
            let service = ServeDir::new(&shell).fallback(ServeFile::new(shell.join("index.html")));
            match service.oneshot(request).await {
                Ok(response) => response.map(axum::body::Body::new),
                Err(_) => cannot(&method, &path),
            }
        }
    })
}

/// A known path with another method: Express answers "Cannot POST /x" with 404, not 405.
pub async fn method_not_allowed(request: Request) -> Response {
    cannot(request.method(), request.uri().path())
}

/// Node keeps handling a request after the client has gone away (e.g. a page navigates right after a save); hyper
/// would drop the handler future instead and cancel a write half way. Changes therefore run as their own task.
pub async fn run_changes_to_completion(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if matches!(request.method(), &axum::http::Method::GET | &axum::http::Method::HEAD | &axum::http::Method::OPTIONS) {
        return next.run(request).await;
    }
    match tokio::spawn(next.run(request)).await {
        Ok(response) => response,
        Err(_) => axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Express `res.redirect(url)`: 302 with `Location` and the plain text body "Found. Redirecting to <url>".
pub fn express_redirect(location: &str) -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        axum::http::StatusCode::FOUND,
        [
            (axum::http::header::LOCATION, location.to_string()),
            (axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8".to_string()),
        ],
        format!("Found. Redirecting to {location}"),
    )
        .into_response()
}

/// Header the middleware below sets for the handlers; anything the client sends under this name is dropped.
pub const CLIENT_IP_HEADER: &str = "x-forga-client-ip";

/// Express `req.ip`: the socket peer, or with a trusted proxy (`FORGA_TRUST_PROXY`) the first `X-Forwarded-For`
/// entry. Without a trusted proxy a forwarded header from the client must never count (token address allow-lists).
pub async fn client_ip_middleware(
    axum::extract::State(auth): axum::extract::State<crate::auth::AuthState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    request.headers_mut().remove(CLIENT_IP_HEADER);
    let forwarded = if auth.config.trust_proxy.is_some() {
        request
            .headers()
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    } else {
        None
    };
    let ip = forwarded.unwrap_or_else(|| peer.ip().to_string());
    if let Ok(value) = axum::http::HeaderValue::from_str(&ip) {
        request.headers_mut().insert(CLIENT_IP_HEADER, value);
    }
    next.run(request).await
}

/// The `cookie` package of Express writes the attributes as `Max-Age; Domain; Path; Expires; HttpOnly; Secure;
/// SameSite`; the cookie crate of Rust writes another order. Clients and tests that match the text see the same.
pub async fn express_cookie_order(
    axum::extract::State(auth): axum::extract::State<crate::auth::AuthState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // Behind a trusted TLS proxy cookies are `Secure` when the proxy says the request came over HTTPS.
    let proxied_https = auth.config.trust_proxy.is_some()
        && request
            .headers()
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(',').next().unwrap_or("").trim().eq_ignore_ascii_case("https"));
    let mut response = next.run(request).await;
    let cookies: Vec<axum::http::HeaderValue> = response
        .headers()
        .get_all(axum::http::header::SET_COOKIE)
        .iter()
        .cloned()
        .collect();
    if cookies.is_empty() {
        return response;
    }
    let rank = |attribute: &str| -> usize {
        let name = attribute.split('=').next().unwrap_or("").trim().to_ascii_lowercase();
        ["max-age", "domain", "path", "expires", "httponly", "secure", "partitioned", "priority", "samesite"]
            .iter()
            .position(|n| *n == name)
            .unwrap_or(99)
    };
    // Nest `CookiePolicy.secure`: FORGA_SECURE_COOKIES, an HTTPS request behind a trusted proxy, or an https address
    // (setting `brigade.publicUrl`, otherwise FORGA_PUBLIC_URL).
    let proxied_https = proxied_https
        || auth.config.secure_cookies
        || crate::onboarding::public_url(&auth).await.to_ascii_lowercase().starts_with("https://");
    response.headers_mut().remove(axum::http::header::SET_COOKIE);
    for value in cookies {
        let text = value.to_str().unwrap_or("").to_string();
        let mut parts = text.split("; ").map(str::to_string);
        let head = parts.next().unwrap_or_default();
        let mut attributes: Vec<String> = parts.collect();
        if proxied_https && !attributes.iter().any(|a| a.eq_ignore_ascii_case("secure")) {
            attributes.push("Secure".to_string());
        }
        attributes.sort_by_key(|a| rank(a));
        let rebuilt = std::iter::once(head).chain(attributes).collect::<Vec<_>>().join("; ");
        if let Ok(header) = axum::http::HeaderValue::from_str(&rebuilt) {
            response.headers_mut().append(axum::http::header::SET_COOKIE, header);
        }
    }
    response
}

/// Express routes without case sensitivity and decodes the path: `/api/Cost-Recovery/…` and `/api/cost%2Drecovery/…`
/// reach the same module (and its gate for inactive modules). Only the module segment is normalised.
pub fn normalize_module_segment(mut request: axum::extract::Request) -> axum::extract::Request {
    let path = request.uri().path().to_string();
    if let Some(rest) = path.strip_prefix("/api/") {
        let (segment, tail) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        let decoded = {
            let bytes = segment.as_bytes();
            let mut out = Vec::with_capacity(bytes.len());
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'%' && i + 2 < bytes.len() + 0 && i + 2 <= bytes.len() - 1 {
                    if let Ok(v) = u8::from_str_radix(&segment[i + 1..i + 3], 16) {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                }
                out.push(bytes[i]);
                i += 1;
            }
            String::from_utf8_lossy(&out).to_lowercase()
        };
        if decoded != segment {
            let query = request.uri().query().map(|q| format!("?{q}")).unwrap_or_default();
            if let Ok(uri) = format!("/api/{decoded}{tail}{query}").parse::<axum::http::Uri>() {
                *request.uri_mut() = uri;
            }
        }
    }
    request
}

/// API documentation (OpenAPI) is shown to signed-in users only; this server has none: anonymous callers get `401`
/// like from Nest, signed-in ones `404`.
pub async fn docs_placeholder(
    axum::extract::State(auth): axum::extract::State<crate::auth::AuthState>,
    jar: axum_extra::extract::CookieJar,
    headers: axum::http::HeaderMap,
) -> Result<axum::response::Response, crate::error::ForgaError> {
    crate::guard::require_user(&auth, &jar, &headers).await?;
    Err(crate::error::ForgaError::not_found())
}
