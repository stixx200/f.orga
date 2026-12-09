//! Module `mcp`: an MCP server (Model Context Protocol, "Streamable HTTP") for AI assistants such as Claude or Cursor.
//!
//! `POST /api/mcp` takes JSON-RPC 2.0 (`initialize`, `ping`, `tools/list`, `tools/call`). The server is stateless and only
//! accepts `Authorization: Bearer forga_pat_…`, the personal access token of a user: no cookie, no service token, no
//! CSRF path. The assistant acts as the user and never with more than the user holds (`forga-core::personal_tokens`).
//!
//! Security rules of this module:
//! - Access needs the module to be active (the module gate answers `modules.inactive` otherwise), the permission
//!   `mcp.use` in the token, and for each tool one of its scopes.
//! - A tool is one fixed read-only request to an existing endpoint (`tools.rs`). It runs through the router of the
//!   server itself with the token of the caller, so permissions, department filters, privacy locks and validation are
//!   those of the interface. There is no tool for arbitrary endpoints.
//! - 60 tool calls per minute and token (`429` `mcp.rateLimited`); every call is audited with tool and token, without
//!   arguments and without data of persons (`mcp.tool-called`).
//! - A browser `Origin` must be the address of f.orga itself (protection against DNS rebinding).
//! - Answers are cut at 100 entries of a list and at 2 MB.

mod tools;

use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use serde_json::{json, Map, Value};
use sqlx::Row;
use tower::ServiceExt;

use forga_core::auth::{AuthState, AuthedUser, PERSONAL_TOKEN_PREFIX};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_permission, require_user};
use forga_core::password::hash_secret;
use forga_core::rate_limits::{self, RateLimitRule};

use tools::{by_name, TOOLS};

pub const USE: &str = "mcp.use";
pub const SETTINGS: &str = "mcp.settings";
/// Newest first; a client that asks for another version gets the newest.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18"];
const CALLS_PER_MINUTE: i32 = 60;
const MAX_LIST_ITEMS: usize = 100;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_REQUEST_BYTES: usize = 256 * 1024;
const AUDIT_ACTION: &str = "mcp.tool-called";

/// Holds the router of the whole server, set once it is built, so tools run through it.
#[derive(Clone, Default)]
pub struct Dispatcher(Arc<OnceLock<Router>>);

impl Dispatcher {
    pub fn new() -> Self {
        Self::default()
    }

    /// The finished application (with all layers). Called once at start.
    pub fn set(&self, app: Router) {
        let _ = self.0.set(app);
    }
}

#[derive(Clone)]
struct McpState {
    auth: AuthState,
    dispatcher: Dispatcher,
}

pub fn routes(auth: AuthState, dispatcher: Dispatcher) -> Router {
    Router::new()
        .route("/api/mcp", get(not_allowed).post(rpc).delete(not_allowed))
        .route("/api/mcp/info", get(info))
        .with_state(McpState { auth, dispatcher })
}

/// No server-initiated stream and no sessions: `GET` and `DELETE` are not offered.
async fn not_allowed() -> Response {
    let mut response = ForgaError::new(StatusCode::METHOD_NOT_ALLOWED, "mcp.methodNotAllowed").into_response();
    response.headers_mut().insert(header::ALLOW, HeaderValue::from_static("POST"));
    response
}

fn rpc_result(id: &Value, result: Value) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })).into_response()
}

fn unauthorized() -> Response {
    let mut response = ForgaError::new(StatusCode::UNAUTHORIZED, "auth.required").into_response();
    response.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

/// A request from a browser page must come from f.orga itself: the `Origin` has the host of the request.
fn origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    let origin_host = origin.split_once("://").map(|(_, rest)| rest.trim_end_matches('/')).unwrap_or("");
    !host.is_empty() && origin_host.eq_ignore_ascii_case(host)
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|t| t.trim().to_string())
        .filter(|t| t.starts_with(PERSONAL_TOKEN_PREFIX))
}

fn client_ip(headers: &HeaderMap) -> Option<String> {
    headers
        .get(forga_core::web_serving::CLIENT_IP_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

async fn rpc(State(state): State<McpState>, request: Request) -> Response {
    match handle(&state, request).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn handle(state: &McpState, request: Request) -> ApiResult<Response> {
    let (parts, body) = request.into_parts();
    if !origin_allowed(&parts.headers) {
        return Ok(ForgaError::new(StatusCode::FORBIDDEN, "mcp.originForbidden").into_response());
    }
    // Only the personal access token, no cookie.
    let Some(token) = bearer(&parts.headers) else {
        return Ok(unauthorized());
    };
    let Some(user) = state.auth.user_from_api_token(&token, client_ip(&parts.headers).as_deref()).await? else {
        return Ok(unauthorized());
    };
    if !AuthState::can(&user, USE) {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden"));
    }
    let bytes = axum::body::to_bytes(body, MAX_REQUEST_BYTES)
        .await
        .map_err(|_| ForgaError::new(StatusCode::PAYLOAD_TOO_LARGE, "mcp.requestTooLarge"))?;
    let message: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => return Ok(rpc_error(&Value::Null, -32700, "Parse error")),
    };
    // Batches were removed from the protocol (2025-06-18) and are not supported.
    let Some(object) = message.as_object() else {
        return Ok(rpc_error(&Value::Null, -32600, "Invalid request: batches are not supported"));
    };
    let id = object.get("id").cloned();
    let method = object.get("method").and_then(Value::as_str).unwrap_or("");
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || method.is_empty() {
        return Ok(rpc_error(id.as_ref().unwrap_or(&Value::Null), -32600, "Invalid request"));
    }
    // A notification (no `id`) is answered with 202 and no body.
    let Some(id) = id else {
        return Ok(StatusCode::ACCEPTED.into_response());
    };
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    Ok(match method {
        "initialize" => rpc_result(&id, initialize(&params, &user)),
        "ping" => rpc_result(&id, json!({})),
        "tools/list" => rpc_result(&id, json!({ "tools": list_tools(&user) })),
        "tools/call" => call_tool(state, &id, &params, &user, &token, &parts.headers, parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0)).await?,
        _ => rpc_error(&id, -32601, "Method not found"),
    })
}

fn german(user: &AuthedUser) -> bool {
    user.language != "en"
}

fn initialize(params: &Value, user: &AuthedUser) -> Value {
    let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
    let version = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "f.orga", "version": env!("CARGO_PKG_VERSION") },
        "instructions": if german(user) {
            "f.orga der Feuerwehr. Alle Werkzeuge lesen nur und liefern genau das, was der Benutzer in der Oberfläche sehen darf."
        } else {
            "f.orga of the fire brigade. All tools only read and return exactly what the user may see in the interface."
        },
    })
}

fn list_tools(user: &AuthedUser) -> Vec<Value> {
    let de = german(user);
    TOOLS
        .iter()
        .filter(|t| t.allowed(&user.permissions))
        .map(|t| {
            json!({
                "name": t.name,
                "title": t.name.replace('_', " "),
                "description": if de { t.de } else { t.en },
                "inputSchema": t.input_schema(de),
                "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
            })
        })
        .collect()
}

fn tool_result(value: Value, is_error: bool) -> Value {
    let structured = if value.is_object() { value } else { json!({ "items": value }) };
    json!({ "content": [{ "type": "text", "text": structured.to_string() }], "structuredContent": structured, "isError": is_error })
}

fn tool_error(code: &str, status: u16) -> Value {
    tool_result(json!({ "error": { "code": code, "status": status } }), true)
}

async fn call_tool(
    state: &McpState,
    id: &Value,
    params: &Value,
    user: &AuthedUser,
    token: &str,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> ApiResult<Response> {
    let Some(tool) = params.get("name").and_then(Value::as_str).and_then(by_name) else {
        return Ok(rpc_error(id, -32602, "Unknown tool"));
    };
    let arguments = match params.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Ok(rpc_error(id, -32602, "Invalid params: arguments must be an object")),
    };
    let target = match tool.request_target(&arguments) {
        Ok(target) => target,
        Err(message) => return Ok(rpc_error(id, -32602, &format!("Invalid params: {message}"))),
    };
    // Per token, counted for every call that reached a known tool.
    let rule = RateLimitRule { limit: CALLS_PER_MINUTE, window_ms: 60_000, block_ms: None };
    if !rate_limits::hit(&state.auth.db, "mcp.calls", &hash_secret(token), &rule).await? {
        return Err(ForgaError::new(StatusCode::TOO_MANY_REQUESTS, "mcp.rateLimited"));
    }
    let (result, ok, status) = if !tool.allowed(&user.permissions) {
        (tool_error("auth.forbidden", 403), false, 403)
    } else {
        match run(state, &target, token, headers, peer).await {
            Ok((status, value)) if status.is_success() => (tool_result(limit_list(value), false), true, status.as_u16()),
            Ok((status, value)) => {
                let code = value.get("code").and_then(Value::as_str).unwrap_or("mcp.endpointFailed");
                (tool_error(code, status.as_u16()), false, status.as_u16())
            }
            Err(code) => (tool_error(code, 500), false, 500),
        }
    };
    audit(state, user, token, tool.name, ok, status).await;
    Ok(rpc_result(id, result))
}

/// A list is cut at 100 entries; the answer says so and how many there are.
fn limit_list(value: Value) -> Value {
    match value {
        Value::Array(items) if items.len() > MAX_LIST_ITEMS => {
            let total = items.len();
            json!({
                "items": items.into_iter().take(MAX_LIST_ITEMS).collect::<Vec<_>>(),
                "total": total,
                "truncated": true,
                "hint": format!("Only the first {MAX_LIST_ITEMS} of {total} entries are shown. Narrow the request with filters."),
            })
        }
        other => other,
    }
}

/// The request through the router of the server with the token of the caller. The client address and the proxy headers
/// are handed on, so the address filter of the token and the logs see the real client.
async fn run(
    state: &McpState,
    target: &str,
    token: &str,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> Result<(StatusCode, Value), &'static str> {
    let app = state.dispatcher.0.get().ok_or("mcp.notReady")?.clone();
    let mut builder = Request::builder()
        .method(Method::GET)
        .uri(target)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::ACCEPT, "application/json");
    for name in ["x-forwarded-for", "x-forwarded-proto", "host"] {
        if let Some(value) = headers.get(name) {
            builder = builder.header(name, value);
        }
    }
    let mut request = builder.body(Body::empty()).map_err(|_| "mcp.endpointFailed")?;
    if let Some(peer) = peer {
        request.extensions_mut().insert(ConnectInfo(peer));
    }
    let response = app.oneshot(request).await.map_err(|_| "mcp.endpointFailed")?;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), MAX_RESPONSE_BYTES)
        .await
        .map_err(|_| "mcp.responseTooLarge")?;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok((status, value))
}

/// Audit without arguments and without data of persons: tool, token and result only.
async fn audit(state: &McpState, user: &AuthedUser, token: &str, tool: &str, ok: bool, status: u16) {
    let token_id: Option<uuid::Uuid> = sqlx::query_scalar("select id from core.api_token where hash = $1")
        .bind(hash_secret(token))
        .fetch_optional(&state.auth.db.pool)
        .await
        .ok()
        .flatten();
    let _ = state
        .auth
        .audit(
            AUDIT_ACTION,
            json!({ "tool": tool, "tokenId": token_id.map(|t| t.to_string()), "ok": ok, "status": status, "source": "mcp" }),
            Some(user.id),
            None,
        )
        .await;
}

/// `GET /api/mcp/info` for the administration page: address, tools and usage.
async fn info(State(state): State<McpState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let auth = &state.auth;
    let user = require_user(auth, &jar, &headers).await?;
    // A token never reads the administration page.
    if user.via_token {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.sessionRequired"));
    }
    require_permission(auth, &user, SETTINGS).await?;
    let base = forga_core::onboarding::public_url(auth).await;
    let url = (!base.is_empty()).then(|| format!("{}/api/mcp", base.trim_end_matches('/')));
    let tools: Vec<Value> = TOOLS
        .iter()
        .map(|t| json!({ "name": t.name, "description": { "de": t.de, "en": t.en }, "scopes": t.scopes, "readOnly": true }))
        .collect();
    let mut read_scopes: Vec<&str> = std::iter::once(USE).chain(TOOLS.iter().flat_map(|t| t.scopes.iter().copied())).collect();
    read_scopes.sort_unstable();
    read_scopes.dedup();
    let calls: i64 = sqlx::query_scalar(
        r#"select count(*)::bigint from core.audit where action = $1 and "timestamp" > now() - interval '24 hours'"#,
    )
    .bind(AUDIT_ACTION)
    .fetch_one(&auth.db.pool)
    .await?;
    let rows = sqlx::query(
        r#"select "timestamp", user_id, details from core.audit where action = $1 order by "timestamp" desc limit 20"#,
    )
    .bind(AUDIT_ACTION)
    .fetch_all(&auth.db.pool)
    .await?;
    let last: Vec<Value> = rows
        .iter()
        .map(|r| {
            let at: chrono::DateTime<chrono::Utc> = r.get("timestamp");
            let details: Value = r.get("details");
            json!({
                "at": at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "tool": details.get("tool").and_then(Value::as_str).unwrap_or(""),
                "ok": details.get("ok").and_then(Value::as_bool).unwrap_or(false),
                "userId": r.get::<Option<String>, _>("user_id"),
            })
        })
        .collect();
    Ok(Json(json!({
        "url": url,
        "protocolVersions": PROTOCOL_VERSIONS,
        "tools": tools,
        "readScopes": read_scopes,
        "usage": { "callsLast24Hours": calls, "lastCalls": last },
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_must_be_the_own_address() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "forga.example.org".parse().unwrap());
        assert!(origin_allowed(&headers));
        headers.insert(header::ORIGIN, "https://forga.example.org".parse().unwrap());
        assert!(origin_allowed(&headers));
        headers.insert(header::ORIGIN, "https://evil.example.com".parse().unwrap());
        assert!(!origin_allowed(&headers));
        headers.insert(header::ORIGIN, "null".parse().unwrap());
        assert!(!origin_allowed(&headers));
    }

    #[test]
    fn only_personal_tokens_count() {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer forga_pat_abc".parse().unwrap());
        assert_eq!(bearer(&headers).as_deref(), Some("forga_pat_abc"));
        headers.insert(header::AUTHORIZATION, "Bearer forga_servicetoken".parse().unwrap());
        assert_eq!(bearer(&headers), None);
        headers.remove(header::AUTHORIZATION);
        assert_eq!(bearer(&headers), None);
    }

    #[test]
    fn long_lists_are_cut_and_say_so() {
        let list = Value::Array((0..150).map(|i| json!(i)).collect());
        let cut = limit_list(list);
        assert_eq!(cut["items"].as_array().unwrap().len(), 100);
        assert_eq!(cut["total"], 150);
        assert_eq!(cut["truncated"], true);
        assert_eq!(limit_list(json!([1, 2])), json!([1, 2]));
    }

    #[test]
    fn the_protocol_is_negotiated_to_a_known_version() {
        let user_params = json!({ "protocolVersion": "2025-06-18" });
        let mut permissions = std::collections::HashMap::new();
        permissions.insert(USE.to_string(), json!("brigade"));
        let user = AuthedUser {
            id: uuid::Uuid::nil(),
            username: "u".into(),
            display_name: "U".into(),
            person_id: None,
            language: "de".into(),
            email: None,
            receive_digest: false,
            hidden_tasks: json!([]),
            permissions,
            elevated_until: None,
            session_persistent: false,
            mfa_enrolled: false,
            password_hash_present: false,
            oidc_subject: None,
            locked_permissions: Default::default(),
            session_id: None,
            idle_minutes: None,
            impersonator: None,
            via_token: true,
        };
        assert_eq!(initialize(&user_params, &user)["protocolVersion"], "2025-06-18");
        assert_eq!(initialize(&json!({ "protocolVersion": "1999-01-01" }), &user)["protocolVersion"], "2025-11-25");
        // Only the tool without further scope is offered to a token with the module permission alone.
        let names: Vec<_> = list_tools(&user).iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, vec!["list_my_tasks"]);
    }
}
