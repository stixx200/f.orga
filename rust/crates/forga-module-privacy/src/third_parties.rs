//! Third-party search / access report / erasure (Nest `ThirdPartiesController`, L14).

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{Duration, Utc};
use forga_core::auth::AuthState;
use forga_core::crypto::server_key;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_permission, require_user};
use forga_core::history::{self, HistoryActor};
use forga_core::person_data::Language;
use forga_core::third_party;
use forga_core::validate::{invalid, parse_body, text};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::write::{audit, authorize, PRIVACY_MANAGE};

const ACCESS_REPORT_DAYS: i64 = 30;
const REQUEST_ENTITY: &str = "privacy.request";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/privacy/third-parties", get(search))
        .route("/api/privacy/third-parties/access-reports", post(create_report))
        .route("/api/privacy/third-parties/erasure", post(erase))
        .with_state(auth)
}

#[derive(Deserialize)]
struct SearchQuery {
    q: Option<String>,
}

async fn search(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<SearchQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let language = Language::parse(&user.language);
    let hits = third_party::search(&auth.db.pool, q.q.as_deref().unwrap_or(""), language).await?;
    Ok(Json(json!(hits)))
}

fn parse_refs(raw: Option<Vec<Value>>) -> ApiResult<Vec<(String, String)>> {
    let raw = raw.unwrap_or_default();
    if raw.is_empty() || raw.len() > 200 {
        return Err(invalid("refs", "Array must have between 1 and 200 items"));
    }
    let mut refs = Vec::new();
    for (i, item) in raw.iter().enumerate() {
        let source = item
            .get("source")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid(&format!("refs.{i}.source"), "required"))?;
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid(&format!("refs.{i}.id"), "required"))?;
        if source.is_empty() || id.is_empty() {
            return Err(invalid(&format!("refs.{i}"), "Invalid ref"));
        }
        refs.push((source.to_string(), id.to_string()));
    }
    // Validate sources exist (Nest `bySource` before create).
    let _ = third_party::by_source(&refs)?;
    Ok(refs)
}

async fn create_report(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        name: String,
        address: Option<String>,
        refs: Option<Vec<Value>>,
        language: Option<String>,
        request_id: Option<String>,
    }
    let input: Input = parse_body(body)?;
    let name = text("name", &input.name, 200)?;
    if name.chars().count() < 2 {
        return Err(invalid("name", "Too small: expected string to have >=2 characters"));
    }
    let address = text("address", input.address.as_deref().unwrap_or(""), 500)?;
    let refs = parse_refs(input.refs)?;
    let language = input.language.unwrap_or_else(|| "de".into());
    if language != "de" && language != "en" {
        return Err(invalid("language", "Invalid option: expected one of \"de\"|\"en\""));
    }
    if let Some(r) = &input.request_id {
        Uuid::parse_str(r).map_err(|_| ForgaError::bad_request("privacy.requestMismatch"))?;
    }
    let key = server_key(auth.config.secret_key.as_deref())
        .ok_or_else(|| ForgaError::new(StatusCode::SERVICE_UNAVAILABLE, "privacy.noSecretKey"))?;
    let pool = &auth.db.pool;
    if let Some(request_id) = &input.request_id {
        let request = sqlx::query("select third_party, kind from privacy.request where id = $1")
            .bind(Uuid::parse_str(request_id).unwrap())
            .fetch_optional(pool)
            .await?;
        let matches = request.is_some_and(|r| {
            r.get::<Option<Value>, _>("third_party").is_some() && r.get::<String, _>("kind") == "access"
        });
        if !matches {
            return Err(ForgaError::bad_request("privacy.requestMismatch"));
        }
    }
    let id = Uuid::now_v7();
    let expires_at = Utc::now() + Duration::days(ACCESS_REPORT_DAYS);
    let third_party_json = json!({
        "name": name,
        "address": address,
        "refs": refs.iter().map(|(s, i)| json!({ "source": s, "id": i })).collect::<Vec<_>>(),
    });
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"insert into privacy.document
           (id, kind, person_id, third_party, language, include_json, status, created_at, created_by, expires_at, request_id)
           values ($1, 'access-report', null, $2, $3, false, 'pending', now(), $4, $5, $6)"#,
    )
    .bind(id)
    .bind(&third_party_json)
    .bind(&language)
    .bind(user.id.to_string())
    .bind(expires_at)
    .bind(&input.request_id)
    .execute(&mut *tx)
    .await?;
    if let Some(request_id) = &input.request_id {
        let request = Uuid::parse_str(request_id).unwrap();
        let before = history::load_fields(&mut tx, REQUEST_ENTITY, request, &[], &[])
            .await?
            .unwrap_or_default();
        sqlx::query("update privacy.request set access_report_document_id = $2 where id = $1")
            .bind(request)
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        if history::record_updated(
            &mut tx,
            &HistoryActor::from(&user),
            REQUEST_ENTITY,
            request,
            None,
            &before,
            &[],
        )
        .await?
        {
            history::bump_version(&mut tx, REQUEST_ENTITY, request).await?;
        }
    }
    tx.commit().await?;
    audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.access-report-created",
        json!({
            "thirdParty": true,
            "documentId": id.to_string(),
            "language": language,
            "places": refs.len(),
            "requestId": input.request_id,
        }),
    )
    .await?;
    let dto = crate::write::report_dto_for(pool, id).await?;
    let pool = pool.clone();
    tokio::spawn(async move {
        let _ = crate::access_report::generate(&pool, id, key).await;
    });
    Ok((StatusCode::ACCEPTED, Json(dto)))
}

async fn erase(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        refs: Option<Vec<Value>>,
        reason: String,
        request_id: Option<String>,
    }
    let input: Input = parse_body(body)?;
    let reason = text("reason", &input.reason, 2000)?;
    if reason.chars().count() < 10 {
        return Err(invalid("reason", "Too small: expected string to have >=10 characters"));
    }
    let refs = parse_refs(input.refs)?;
    if let Some(request_id) = &input.request_id {
        let request = sqlx::query("select third_party, kind from privacy.request where id = $1")
            .bind(Uuid::parse_str(request_id).map_err(|_| ForgaError::bad_request("privacy.requestMismatch"))?)
            .fetch_optional(&auth.db.pool)
            .await?;
        let matches = request.is_some_and(|r| {
            r.get::<Option<Value>, _>("third_party").is_some() && r.get::<String, _>("kind") == "erasure"
        });
        if !matches {
            return Err(ForgaError::bad_request("privacy.requestMismatch"));
        }
    }
    let results = third_party::erase(&auth.db.pool, &refs).await?;
    let mut anonymized = 0i64;
    let mut deleted = 0i64;
    let mut kept = 0i64;
    for r in &results {
        match r.get("outcome").and_then(Value::as_str) {
            Some("anonymized") => anonymized += 1,
            Some("deleted") => deleted += 1,
            _ => kept += 1,
        }
    }
    let mut sources: Vec<&str> = refs.iter().map(|(src, _)| src.as_str()).collect();
    sources.sort_unstable();
    sources.dedup();
    let mut details = json!({
        "counts": { "anonymized": anonymized, "deleted": deleted, "kept": kept },
        "sources": sources,
        "reason": reason,
    });
    if let Some(rid) = &input.request_id {
        details["requestId"] = json!(rid);
    }
    audit(
        &auth.db.pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.third-party-erased",
        details,
    )
    .await?;
    Ok(Json(json!({ "results": results })))
}
