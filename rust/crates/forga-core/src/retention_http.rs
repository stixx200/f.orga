//! Retention HTTP API (Nest `RetentionController`): categories, run, list „Aussonderung“,
//! offer / decide / defer / execute. ZIP export matches Nest `RetentionExport` (list PDF, CSV,
//! JSON, per-record PDF + attachments).

use std::collections::{BTreeMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::auth::{AuthState, AuthedUser};
use crate::error::{ApiResult, ForgaError};
use crate::guard::{require_csrf_for, require_permission, require_user};
use crate::history::{self, HistoryActor};
use crate::retention::{self, parse_rules};
use crate::retention_export;
use crate::validate::berlin_today;

const HIDDEN: [&str; 2] = ["label", "neutralLabel"];
const HISTORY_ENTITY: &str = "core.retention_case";

const SETTINGS: &str = "core.settings.manage";
const RETENTION_PERM: &str = "core.retention.manage";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/retention/categories", get(categories))
        .route("/api/core/retention/run", post(run))
        .route("/api/core/retention/cases", get(list_cases))
        .route("/api/core/retention/cases/offer", post(offer))
        .route("/api/core/retention/cases/decide", post(decide))
        .route("/api/core/retention/cases/defer", post(defer))
        .route("/api/core/retention/cases/execute", post(execute))
        .route("/api/core/retention/offers/{offer_id}/export", get(export_offer))
        .with_state(auth)
}

fn denied(permissions: &[&str]) -> ForgaError {
    let mut error = ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden");
    error.body.permissions = Some(permissions.iter().map(|p| p.to_string()).collect());
    error
}

async fn require_any(auth: &AuthState, user: &AuthedUser, permissions: &[&str]) -> ApiResult<()> {
    if permissions.iter().any(|p| AuthState::can(user, p)) {
        return Ok(());
    }
    for permission in permissions {
        if auth.step_up_blocks(user, permission).await? {
            return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled));
        }
    }
    Err(denied(permissions))
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn case_dto(row: &sqlx::postgres::PgRow) -> Value {
    let offered_at: Option<DateTime<Utc>> = row.get("offered_at");
    let executed_at: Option<DateTime<Utc>> = row.get("executed_at");
    let reason: Option<Value> = row.get("reason");
    json!({
        "id": row.get::<Uuid, _>("id").to_string(),
        "category": row.get::<String, _>("category"),
        "ruleKey": row.get::<String, _>("rule_key"),
        "recordId": row.get::<String, _>("record_id"),
        "label": row.get::<String, _>("label"),
        "reason": reason,
        "eventDate": row.get::<String, _>("event_date"),
        "dueSince": row.get::<String, _>("due_since"),
        "attachments": row.get::<i32, _>("attachments"),
        "status": row.get::<String, _>("status"),
        "action": row.get::<String, _>("action"),
        "afterDecision": row.get::<Option<String>, _>("after_decision"),
        "specialCase": row.get::<bool, _>("special_case"),
        "blockedBy": row.get::<Option<String>, _>("blocked_by"),
        "offerId": row.get::<Option<String>, _>("offer_id"),
        "offeredAt": offered_at.map(iso),
        "archive": row.get::<Option<String>, _>("archive"),
        "offerNote": row.get::<Option<String>, _>("offer_note"),
        "decidedOn": row.get::<Option<String>, _>("decided_on"),
        "decisionNote": row.get::<Option<String>, _>("decision_note"),
        "deferredUntil": row.get::<Option<String>, _>("deferred_until"),
        "deferReason": row.get::<Option<String>, _>("defer_reason"),
        "executedAt": executed_at.map(iso),
        "executedAction": row.get::<Option<String>, _>("executed_action"),
        "version": row.get::<i32, _>("version"),
    })
}

const CASE_SELECT: &str = r#"select id, category, rule_key, record_id, label, neutral_label, reason, event_date, due_since,
    attachments, status, action, after_decision, special_case, blocked_by, offer_id, offered_at, archive,
    offer_note, decided_on, decision_note, deferred_until, defer_reason, executed_at, executed_action, version
    from core.retention_case"#;

async fn categories(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_any(&auth, &user, &[SETTINGS, RETENTION_PERM]).await?;
    let mut categories = retention::categories_dto(&auth.db.pool).await?;
    // Order and descriptions of the Nest category registry (module load order).
    static META: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    let meta = META.get_or_init(|| serde_json::from_str(include_str!("retention_category_meta.json")).unwrap_or(Value::Null));
    let order: Vec<&str> = meta.get("order").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    for category in &mut categories {
        let key = category.get("key").and_then(Value::as_str).unwrap_or("").to_string();
        if let Some(description) = meta.get("descriptions").and_then(|d| d.get(&key)) {
            category["description"] = description.clone();
        }
    }
    categories.sort_by_key(|c| {
        let key = c.get("key").and_then(Value::as_str).unwrap_or("");
        order.iter().position(|k| *k == key).unwrap_or(usize::MAX)
    });
    Ok(Json(Value::Array(categories)))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunBody {
    #[serde(default = "default_true")]
    dry_run: bool,
    settings: Option<Value>,
}

fn default_true() -> bool {
    true
}

async fn run(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<RunBody>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    if body.dry_run && body.settings.is_some() {
        require_any(&auth, &user, &[SETTINGS]).await?;
    } else {
        require_any(&auth, &user, &[SETTINGS, RETENTION_PERM]).await?;
    }
    let overrides = if body.dry_run { body.settings.as_ref() } else { None };
    let result = retention::run(&auth.db.pool, body.dry_run, overrides).await?;
    Ok(Json(json!({
        "dryRun": result.dry_run,
        "counts": result.counts,
        "cases": result.cases,
        "effectiveYears": result.effective_years,
        "warnings": result.warnings,
    })))
}

async fn list_cases(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, RETENTION_PERM).await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!("{CASE_SELECT} order by due_since asc, created_at asc")))
        .fetch_all(&auth.db.pool)
        .await?;
    Ok(Json(Value::Array(rows.iter().map(case_dto).collect())))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OfferBody {
    case_ids: Vec<String>,
    archive: String,
    #[serde(default)]
    note: String,
}

async fn offer(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<OfferBody>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, RETENTION_PERM).await?;
    let ids = parse_case_ids(&body.case_ids)?;
    let archive = body.archive.trim();
    if archive.is_empty() || archive.len() > 200 {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    let note = body.note.trim();
    if note.len() > 500 {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    let cases = load_cases(&auth.db.pool, &ids).await?;
    if cases.iter().any(|c| {
        let status: &str = c.get("status");
        status != "due" && status != "offered"
    }) {
        return Err(ForgaError::bad_request("retention.notOfferable"));
    }
    let offer_id = Uuid::now_v7().to_string();
    let note_opt = if note.is_empty() { None } else { Some(note) };
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    for c in &cases {
        let id: Uuid = c.get("id");
        update_case(
            &mut tx,
            &actor,
            id,
            sqlx::query(
                r#"update core.retention_case set status = 'offered', offer_id = $2, offered_at = now(),
                   archive = $3, offer_note = $4 where id = $1"#,
            )
            .bind(id)
            .bind(&offer_id)
            .bind(archive)
            .bind(note_opt),
        )
        .await?;
    }
    tx.commit().await?;
    let categories = category_names(&cases);
    auth.audit(
        "retention.offered",
        json!({ "offerId": offer_id, "categories": categories, "count": cases.len(), "archive": archive }),
        Some(user.id),
        user.impersonator.map(|i| i.id),
    )
    .await?;
    Ok(Json(json!({ "offerId": offer_id })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DecideBody {
    case_ids: Vec<String>,
    decision: String,
    date: String,
    #[serde(default)]
    note: String,
}

async fn decide(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<DecideBody>,
) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, RETENTION_PERM).await?;
    let ids = parse_case_ids(&body.case_ids)?;
    if body.decision != "accepted" && body.decision != "destroyed" {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    if !is_iso_date(&body.date) {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    let note = body.note.trim();
    if note.len() > 500 {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    let cases = load_cases(&auth.db.pool, &ids).await?;
    if cases.iter().any(|c| {
        let status: &str = c.get("status");
        status != "offered" && status != "accepted" && status != "destroyed"
    }) {
        return Err(ForgaError::bad_request("retention.notOffered"));
    }
    let note_opt = if note.is_empty() { None } else { Some(note) };
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    for c in &cases {
        let id: Uuid = c.get("id");
        update_case(
            &mut tx,
            &actor,
            id,
            sqlx::query(
                r#"update core.retention_case set status = $2, decided_on = $3, decision_note = $4 where id = $1"#,
            )
            .bind(id)
            .bind(&body.decision)
            .bind(&body.date)
            .bind(note_opt),
        )
        .await?;
    }
    tx.commit().await?;
    auth.audit(
        "retention.decided",
        json!({
            "categories": category_names(&cases),
            "count": cases.len(),
            "decision": body.decision,
            "date": body.date,
        }),
        Some(user.id),
        user.impersonator.map(|i| i.id),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeferBody {
    case_ids: Vec<String>,
    until: String,
    reason: String,
}

async fn defer(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<DeferBody>,
) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, RETENTION_PERM).await?;
    let ids = parse_case_ids(&body.case_ids)?;
    let reason = body.reason.trim();
    if reason.is_empty() || reason.len() > 500 || !is_iso_date(&body.until) {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    if body.until.as_str() <= berlin_today().as_str() {
        return Err(ForgaError::bad_request("retention.deferInPast"));
    }
    let cases = load_cases(&auth.db.pool, &ids).await?;
    if cases.iter().any(|c| c.get::<String, _>("status") == "done") {
        return Err(ForgaError::bad_request("retention.alreadyDone"));
    }
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    for c in &cases {
        let id: Uuid = c.get("id");
        update_case(
            &mut tx,
            &actor,
            id,
            sqlx::query(
                r#"update core.retention_case set status = 'deferred', deferred_until = $2, defer_reason = $3 where id = $1"#,
            )
            .bind(id)
            .bind(&body.until)
            .bind(reason),
        )
        .await?;
    }
    tx.commit().await?;
    auth.audit(
        "retention.deferred",
        json!({
            "categories": category_names(&cases),
            "count": cases.len(),
            "until": body.until,
            "reason": reason,
        }),
        Some(user.id),
        user.impersonator.map(|i| i.id),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecuteBody {
    case_ids: Vec<String>,
}

async fn execute(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<ExecuteBody>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, RETENTION_PERM).await?;
    let ids = parse_case_ids(&body.case_ids)?;
    let cases = load_cases(&auth.db.pool, &ids).await?;
    let mut failed: Vec<Value> = Vec::new();
    // category|action → cases
    let mut groups: BTreeMap<String, (String, String, Vec<sqlx::postgres::PgRow>)> = BTreeMap::new();
    for c in cases {
        let case_id: Uuid = c.get("id");
        match action_of(&c) {
            Ok(action) => {
                let category: String = c.get("category");
                if !retention::is_ported_category(&category) {
                    failed.push(json!({ "caseId": case_id.to_string(), "code": "retention.categoryUnavailable" }));
                    continue;
                }
                let key = format!("{category}|{action}");
                groups.entry(key).or_insert_with(|| (category, action, Vec::new())).2.push(c);
            }
            Err(code) => failed.push(json!({ "caseId": case_id.to_string(), "code": code })),
        }
    }
    let mut executed = 0i64;
    let now = Utc::now();
    let stored: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'retention'")
        .fetch_optional(&auth.db.pool)
        .await?;
    let rules = parse_rules(stored.as_ref());
    for (_, (category, action, group)) in groups {
        if group.is_empty() {
            continue;
        }
        let record_ids: Vec<String> = group.iter().map(|c| c.get::<String, _>("record_id")).collect();
        let blocked = retention::blocked_codes(&auth.db.pool, &category, &record_ids, &action).await?;
        let mut ready = Vec::new();
        let actor = HistoryActor::from(&user);
        let mut tx = auth.db.pool.begin().await?;
        for c in &group {
            let case_id: Uuid = c.get("id");
            let record_id: String = c.get("record_id");
            if let Some(code) = blocked.get(&record_id) {
                update_case(
                    &mut tx,
                    &actor,
                    case_id,
                    sqlx::query("update core.retention_case set blocked_by = $2 where id = $1")
                        .bind(case_id)
                        .bind(code),
                )
                .await?;
                failed.push(json!({ "caseId": case_id.to_string(), "code": code }));
                continue;
            }
            ready.push(c);
        }
        tx.commit().await?;
        if ready.is_empty() {
            continue;
        }
        let mut ready_count = 0i64;
        for part in ready.chunks(200) {
            let part_ids: Vec<String> = part.iter().map(|c| c.get::<String, _>("record_id")).collect();
            retention::execute_category_records(&auth.db.pool, &category, &part_ids, &action, &rules, now).await?;
            let mut tx = auth.db.pool.begin().await?;
            for c in part {
                let id: Uuid = c.get("id");
                let neutral: String = c.get("neutral_label");
                update_case(
                    &mut tx,
                    &actor,
                    id,
                    sqlx::query(
                        r#"update core.retention_case set status = 'done', label = $2, neutral_label = $2, blocked_by = null,
                           executed_at = now(), executed_action = $3 where id = $1"#,
                    )
                    .bind(id)
                    .bind(&neutral)
                    .bind(&action),
                )
                .await?;
            }
            tx.commit().await?;
            ready_count += part.len() as i64;
        }
        executed += ready_count;
        auth.audit(
            "retention.executed",
            json!({ "category": category, "action": action, "count": ready_count }),
            Some(user.id),
            user.impersonator.as_ref().map(|i| i.id),
        )
        .await?;
    }
    Ok(Json(json!({ "executed": executed, "failed": failed })))
}

#[derive(Debug, Deserialize)]
struct ExportQuery {
    lang: Option<String>,
}

async fn export_offer(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(offer_id): Path<String>,
    Query(query): Query<ExportQuery>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, RETENTION_PERM).await?;
    let language = match query.lang.as_deref() {
        Some("en") => "en",
        Some("de") => "de",
        _ => if user.language == "en" { "en" } else { "de" },
    };
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!("{CASE_SELECT} where offer_id = $1 order by category asc, due_since asc")))
        .bind(&offer_id)
        .fetch_all(&auth.db.pool)
        .await?;
    if rows.is_empty() {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "retention.offerNotFound"));
    }
    let (file_name, zip, count) = retention_export::offer_zip(&auth.db.pool, &offer_id, language, &rows).await?;
    auth.audit(
        "retention.exported",
        json!({ "offerId": offer_id, "count": count }),
        Some(user.id),
        user.impersonator.map(|i| i.id),
    )
    .await?;
    let mut response = Response::new(axum::body::Body::from(zip));
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/zip"));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{file_name}\"")) {
        response.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

fn parse_case_ids(ids: &[String]) -> ApiResult<Vec<Uuid>> {
    if ids.is_empty() || ids.len() > 500 {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    let mut out = Vec::with_capacity(ids.len());
    let mut seen = HashSet::new();
    for id in ids {
        let uuid = Uuid::parse_str(id).map_err(|_| ForgaError::bad_request("validation.failed"))?;
        if !seen.insert(uuid) {
            continue;
        }
        out.push(uuid);
    }
    if out.is_empty() {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    Ok(out)
}

fn is_iso_date(value: &str) -> bool {
    chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok() && value.len() == 10
}

async fn load_cases(pool: &sqlx::PgPool, ids: &[Uuid]) -> ApiResult<Vec<sqlx::postgres::PgRow>> {
    let rows = sqlx::query(
        r#"select id, category, rule_key, record_id, label, neutral_label, reason, event_date, due_since,
           attachments, status, action, after_decision, special_case, blocked_by, offer_id, offered_at, archive,
           offer_note, decided_on, decision_note, deferred_until, defer_reason, executed_at, executed_action, version
           from core.retention_case where id = any($1)"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    if rows.len() != ids.iter().collect::<HashSet<_>>().len() {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "retention.caseNotFound"));
    }
    Ok(rows)
}

fn category_names(cases: &[sqlx::postgres::PgRow]) -> Vec<String> {
    let mut set = HashSet::new();
    let mut out = Vec::new();
    for c in cases {
        let cat: String = c.get("category");
        if set.insert(cat.clone()) {
            out.push(cat);
        }
    }
    out
}

fn action_of(c: &sqlx::postgres::PgRow) -> Result<String, &'static str> {
    let status: String = c.get("status");
    let action: String = c.get("action");
    let after: Option<String> = c.get("after_decision");
    if status == "accepted" || status == "destroyed" {
        return after.ok_or("retention.decisionMissing");
    }
    if status == "due" && action != "offer-archive" && action != "none" {
        return Ok(action);
    }
    if status == "due" || status == "offered" {
        return Err("retention.decisionMissing");
    }
    Err(if status == "done" {
        "retention.alreadyDone"
    } else {
        "retention.deferred"
    })
}

async fn update_case(
    tx: &mut sqlx::PgConnection,
    actor: &HistoryActor,
    id: Uuid,
    update: sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>,
) -> ApiResult<()> {
    let before = history::load_fields(tx, "core.retention_case", id, &[], &HIDDEN).await?;
    update.execute(&mut *tx).await?;
    let Some(before) = before else { return Ok(()) };
    let Some(after) = history::load_fields(tx, "core.retention_case", id, &[], &HIDDEN).await? else {
        return Ok(());
    };
    if let Some(changes) = history::updated_changes(&before, &after) {
        history::record_history(
            tx,
            actor,
            history::HistoryEntry {
                entity: HISTORY_ENTITY,
                entity_id: id.to_string(),
                parent: None,
                action: history::UPDATED,
                changes,
            },
        )
        .await?;
        history::bump_version(tx, "core.retention_case", id).await?;
    }
    Ok(())
}
