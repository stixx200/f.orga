//! Info-terminal kiosk HTTP surface (Nest `KioskController` / `KioskService`).
//!
//! Authenticated by the device cookie (`forga_terminal`); see [`terminal_auth`].

mod terminal_auth;
mod service;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use forga_core::auth::AuthState;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::require_csrf;
use forga_core::validate::parse_body;
use serde::Deserialize;
use serde_json::Value;

use self::terminal_auth::{Terminal, TERMINAL_COOKIE};

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/info-terminal/kiosk/session", post(open_session))
        .route("/api/info-terminal/kiosk/terminal", get(terminal_get))
        .route("/api/info-terminal/kiosk/overview", get(overview))
        .route("/api/info-terminal/kiosk/members", get(members))
        .route("/api/info-terminal/kiosk/persons", get(persons))
        .route("/api/info-terminal/kiosk/identify", post(identify))
        .route("/api/info-terminal/kiosk/reports/{report_id}", get(report))
        .route(
            "/api/info-terminal/kiosk/reports/{report_id}/entries/{person_id}",
            put(book).delete(cancel_entry),
        )
        .route("/api/info-terminal/kiosk/keywords", get(keywords))
        .route("/api/info-terminal/kiosk/incidents/matches", post(matches))
        .route("/api/info-terminal/kiosk/incidents", post(create_incident))
        .route("/api/info-terminal/kiosk/sessions/{session_id}", get(session_detail))
        .route(
            "/api/info-terminal/kiosk/sessions/{session_id}/attendance/{person_id}",
            put(check_in).delete(cancel_check_in),
        )
        .route("/api/info-terminal/kiosk/driver-license", post(driver_license))
        .with_state(auth)
}

#[derive(Deserialize)]
struct SessionBody {
    key: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeptQuery {
    department_id: Option<String>,
    q: Option<String>,
}

async fn with_terminal(
    auth: &AuthState,
    jar: &CookieJar,
    headers: &HeaderMap,
    method: Method,
) -> ApiResult<(Terminal, CookieJar)> {
    let ip = terminal_auth::client_ip(headers, &auth.config);
    let key = jar.get(TERMINAL_COOKIE).map(|c| c.value().to_string());
    let (terminal, renew) = terminal_auth::require_terminal(auth, headers, &method, key.as_deref(), &ip).await?;
    let jar = if renew {
        if let Some(key) = key.as_deref() {
            jar.clone().add(terminal_auth::terminal_cookie(&auth.config, key))
        } else {
            jar.clone()
        }
    } else {
        jar.clone()
    };
    Ok((terminal, jar))
}

async fn open_session(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Response> {
    require_csrf(&headers)?;
    let input: SessionBody = parse_body(body)?;
    if input.key.len() < 8 || input.key.len() > 200 {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    let ip = terminal_auth::client_ip(&headers, &auth.config);
    let terminal = terminal_auth::authenticate(&auth, Some(&input.key), &ip).await?;
    let dto = service::terminal_dto(&auth, &terminal).await?;
    let jar = jar.add(terminal_auth::terminal_cookie(&auth.config, &input.key));
    Ok((jar, Json(dto)).into_response())
}

async fn terminal_get(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Response> {
    let (terminal, jar) = with_terminal(&auth, &jar, &headers, Method::GET).await?;
    let dto = service::terminal_dto(&auth, &terminal).await?;
    Ok((jar, Json(dto)).into_response())
}

async fn overview(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<DeptQuery>,
) -> ApiResult<Response> {
    let (terminal, jar) = with_terminal(&auth, &jar, &headers, Method::GET).await?;
    let dto = service::overview(&auth, &terminal, q.department_id.as_deref()).await?;
    Ok((jar, Json(dto)).into_response())
}

async fn members(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<DeptQuery>,
) -> ApiResult<Response> {
    let (terminal, jar) = with_terminal(&auth, &jar, &headers, Method::GET).await?;
    let dto = service::members(&auth, &terminal, q.department_id.as_deref()).await?;
    Ok((jar, Json(dto)).into_response())
}

async fn persons(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<DeptQuery>,
) -> ApiResult<Response> {
    let (terminal, jar) = with_terminal(&auth, &jar, &headers, Method::GET).await?;
    let dto = service::search(&auth, &terminal, q.department_id.as_deref(), q.q.as_deref().unwrap_or("")).await?;
    Ok((jar, Json(dto)).into_response())
}

async fn identify(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<DeptQuery>,
    Json(body): Json<Value>,
) -> ApiResult<Response> {
    let (terminal, jar) = with_terminal(&auth, &jar, &headers, Method::POST).await?;
    #[derive(Deserialize)]
    struct Body {
        code: String,
    }
    let input: Body = parse_body(body)?;
    let code = input.code.trim().to_string();
    if code.len() < 4 || code.len() > 200 {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    let dto = service::identify(&auth, &terminal, q.department_id.as_deref(), &code).await?;
    Ok((jar, Json(dto)).into_response())
}

async fn report(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(report_id): Path<String>,
    Query(q): Query<DeptQuery>,
) -> ApiResult<Response> {
    let (terminal, jar) = with_terminal(&auth, &jar, &headers, Method::GET).await?;
    let dto = service::report(&auth, &terminal, q.department_id.as_deref(), &report_id).await?;
    Ok((jar, Json(dto)).into_response())
}

async fn book(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((report_id, person_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> ApiResult<Response> {
    let (terminal, jar) = with_terminal(&auth, &jar, &headers, Method::PUT).await?;
    let dto = service::book(&auth, &terminal, &report_id, &person_id, body).await?;
    Ok((jar, Json(dto)).into_response())
}

async fn cancel_entry(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((report_id, person_id)): Path<(String, String)>,
    Query(q): Query<DeptQuery>,
) -> ApiResult<Response> {
    let (terminal, jar) = with_terminal(&auth, &jar, &headers, Method::DELETE).await?;
    service::cancel(&auth, &terminal, q.department_id.as_deref(), &report_id, &person_id).await?;
    Ok((jar, StatusCode::NO_CONTENT).into_response())
}

async fn keywords(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Response> {
    let (terminal, jar) = with_terminal(&auth, &jar, &headers, Method::GET).await?;
    let dto = service::keywords(&auth, &terminal).await?;
    Ok((jar, Json(dto)).into_response())
}

async fn matches(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Response> {
    let (terminal, jar) = with_terminal(&auth, &jar, &headers, Method::POST).await?;
    let dto = service::matches(&auth, &terminal, body).await?;
    Ok((jar, Json(dto)).into_response())
}

async fn create_incident(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Response> {
    let (terminal, jar) = with_terminal(&auth, &jar, &headers, Method::POST).await?;
    let dto = service::create_incident(&auth, &terminal, body).await?;
    Ok((StatusCode::CREATED, jar, Json(dto)).into_response())
}

async fn session_detail(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(q): Query<DeptQuery>,
) -> ApiResult<Response> {
    let (terminal, jar) = with_terminal(&auth, &jar, &headers, Method::GET).await?;
    let dto = service::session_detail(&auth, &terminal, q.department_id.as_deref(), &session_id).await?;
    Ok((jar, Json(dto)).into_response())
}

async fn check_in(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((session_id, person_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> ApiResult<Response> {
    let (terminal, jar) = with_terminal(&auth, &jar, &headers, Method::PUT).await?;
    service::check_in(&auth, &terminal, &session_id, &person_id, body).await?;
    Ok((jar, StatusCode::NO_CONTENT).into_response())
}

async fn cancel_check_in(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((session_id, person_id)): Path<(String, String)>,
    Query(q): Query<DeptQuery>,
) -> ApiResult<Response> {
    let (terminal, jar) = with_terminal(&auth, &jar, &headers, Method::DELETE).await?;
    service::cancel_check_in(&auth, &terminal, q.department_id.as_deref(), &session_id, &person_id).await?;
    Ok((jar, StatusCode::NO_CONTENT).into_response())
}

async fn driver_license(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Response> {
    let (terminal, jar) = with_terminal(&auth, &jar, &headers, Method::POST).await?;
    let dto = service::driver_license(&auth, &terminal, body).await?;
    Ok((jar, Json(dto)).into_response())
}
