//! Data-subject requests (Nest `PrivacyRequestsController` / `PrivacyRequests`): list, get, create, update,
//! extend, close, reopen, recipients, assignees, person tab, "My area", reply PDF and erasure.
//!
//! Historized (`privacy.request`); audit like Nest. CSRF + step-up via [`authorize`] on writes.
//! Erasure check/execute uses `forga_core::person_data`. Instant self-service creates the request + document
//! and generates the access-report PDF in the background.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Duration, Utc};
use forga_core::access::{assert_version, grant, Grant};
use forga_core::auth::AuthState;
use forga_core::crypto::server_key;
use forga_core::digest::{DeadlineInput, Text};
use forga_core::documents::{self, Block, LetterOptions};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor};
use forga_core::person_data::{self, ErasureOutcome};
use forga_core::validate::{berlin_today, check_date, invalid, parse_body, text};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::notice::{fill_placeholders, privacy_contacts, privacy_texts};
use crate::register::{activity_name_for, is_active_key};
use crate::write::{
    audit, authorize, bad, close_request_done, iso, is_uuid, not_found, setting_value, PRIVACY_MANAGE,
};

const ENTITY: &str = "privacy.request";
const RESTRICTION_ENTITY: &str = "privacy.restriction";
const OPEN: &[&str] = &["received", "in-review", "extended"];
const KINDS: &[&str] = &[
    "access",
    "rectification",
    "erasure",
    "restriction",
    "objection",
    "consent-withdrawal",
];
const CHANNELS: &[&str] = &["letter", "email", "in-person", "my-area"];
const THIRD_PARTY_KINDS: &[&str] = &["access", "rectification", "erasure", "objection"];
const RECTIFICATION_PERMISSION: &str = "masterdata.persons.write";
const ACCESS_REPORT_DAYS: i64 = 30;

const COLUMNS: &str = r#"id, person_id, third_party, kind, received_on, channel, identity_checked, identity_note,
    content, language, activity_key, activity, due_on, extended_until, extension_reason, extension_notified_on,
    status, closed_on, rejection_reason, assignee_id, notes, recipients, access_report_document_id, rectification,
    erasure, created_at, created_by, version"#;

const KIND_LABELS: &[(&str, &str, &str)] = &[
    ("access", "Auskunft", "Access"),
    ("rectification", "Berichtigung", "Rectification"),
    ("erasure", "Löschung", "Erasure"),
    ("restriction", "Einschränkung der Verarbeitung", "Restriction of processing"),
    ("objection", "Widerspruch", "Objection"),
    ("consent-withdrawal", "Widerruf einer Einwilligung", "Withdrawal of consent"),
];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/privacy/requests", get(list).post(create))
        .route("/api/privacy/requests/{id}", get(get_one).put(update))
        .route("/api/privacy/requests/{id}/extend", post(extend))
        .route("/api/privacy/requests/{id}/extension-notified", post(extension_notified))
        .route("/api/privacy/requests/{id}/close", post(close))
        .route("/api/privacy/requests/{id}/reopen", post(reopen))
        .route("/api/privacy/requests/{id}/recipients", put(recipients))
        .route("/api/privacy/requests/{id}/reply.pdf", get(reply_pdf))
        .route("/api/privacy/requests/{id}/erasure", get(erasure_check).post(erasure_execute))
        .route("/api/privacy/assignees", get(assignees))
        .route("/api/privacy/persons/{person_id}", get(person_privacy))
        .route("/api/privacy/me", get(me))
        .route("/api/privacy/me/requests", post(me_request_access))
        .route("/api/privacy/me/rectifications", post(me_rectification))
        .route("/api/privacy/rectifications/{id}", get(rectification_view))
        .route("/api/privacy/rectifications/{id}/corrected", post(rectification_corrected))
        .with_state(auth)
}

/// Open-request / rectification deadlines (Nest `PrivacyRequests` / `Rectifications` providers).
pub(crate) async fn deadlines(db: forga_core::db::Db) -> anyhow::Result<Vec<DeadlineInput>> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "select id, kind, received_on, due_on, extended_until, status, extension_notified_on, person_id, rectification
         from privacy.request where status = any($1)"
    )))
    .bind(OPEN)
    .fetch_all(&db.pool)
    .await?;
    let mut out = Vec::new();
    for r in &rows {
        let id: Uuid = r.get("id");
        let kind: String = r.get("kind");
        let received_on: String = r.get("received_on");
        let due_on: String = r.get("due_on");
        let extended_until: Option<String> = r.get("extended_until");
        let status: String = r.get("status");
        let extension_notified_on: Option<String> = r.get("extension_notified_on");
        let deadline = extended_until.clone().unwrap_or_else(|| due_on.clone());
        let (de, en) = kind_label(&kind);
        let label = format_day_de(&received_on);
        out.push(DeadlineInput {
            id: format!("privacy-request:{id}"),
            kind: "privacy-request".into(),
            title: Text::new(
                format!("Datenschutzanfrage beantworten: {de}"),
                format!("Answer data protection request: {en}"),
            ),
            subject_type: "privacy.request".into(),
            subject_id: id.to_string(),
            subject_label: label.clone(),
            due_on: deadline.clone(),
            lead_days: 366,
            department_ids: vec![],
            permissions: vec![PRIVACY_MANAGE.into()],
            person_ids: None,
            group: None,
            health: false,
            person_id: None,
            to: Some(format!("/privacy/requests/{id}")),
            held: true,
        });
        if status == "extended" && extension_notified_on.is_none() {
            out.push(DeadlineInput {
                id: format!("privacy-extension:{id}"),
                kind: "privacy-extension-notice".into(),
                title: Text::new(
                    "Person über die Fristverlängerung unterrichten",
                    "Tell the person about the extended period",
                ),
                subject_type: "privacy.request".into(),
                subject_id: id.to_string(),
                subject_label: label,
                due_on: due_on.clone(),
                lead_days: 366,
                department_ids: vec![],
                permissions: vec![PRIVACY_MANAGE.into()],
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: Some(format!("/privacy/requests/{id}")),
                held: true,
            });
        }
        // Open rectifications not yet corrected → task for `masterdata.persons.write`.
        let rectification: Option<Value> = r.get("rectification");
        let person_id: Option<String> = r.get("person_id");
        if kind == "rectification"
            && person_id.is_some()
            && rectification
                .as_ref()
                .and_then(|v| v.get("correctedAt"))
                .map(|c| c.is_null())
                .unwrap_or(false)
        {
            let area = rectification
                .as_ref()
                .and_then(|v| v.get("area"))
                .and_then(Value::as_str)
                .unwrap_or("other");
            let area_label = area_label(area);
            let depts = person_departments(&db.pool, person_id.as_deref().unwrap())
                .await
                .unwrap_or_else(forga_core::error::log_default);
            out.push(DeadlineInput {
                id: format!("privacy-rectification:{id}"),
                kind: "privacy-rectification".into(),
                title: Text::new(
                    format!("Berichtigung prüfen: {}", area_label["de"].as_str().unwrap_or("")),
                    format!("Check rectification: {}", area_label["en"].as_str().unwrap_or("")),
                ),
                subject_type: "privacy.rectification".into(),
                subject_id: id.to_string(),
                subject_label: format_day_de(&received_on),
                due_on: deadline,
                lead_days: 366,
                department_ids: depts,
                permissions: vec![RECTIFICATION_PERMISSION.into()],
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: Some(format!("/privacy/rectifications/{id}")),
                held: false,
            });
        }
    }
    Ok(out)
}

pub(crate) fn kind_label(kind: &str) -> (&str, &str) {
    KIND_LABELS
        .iter()
        .find(|(k, _, _)| *k == kind)
        .map(|(_, de, en)| (*de, *en))
        .unwrap_or((kind, kind))
}

fn format_day_de(date: &str) -> String {
    format_day(date, "de")
}

/// Nest `formatDay`: `21.10.2026` (de) or `2026-10-21` (en).
pub(crate) fn format_day(date: &str, language: &str) -> String {
    if date.is_empty() {
        return String::new();
    }
    let day = date.get(..10).unwrap_or(date);
    let parts: Vec<&str> = day.split('-').collect();
    if parts.len() == 3 && language == "de" {
        format!("{}.{}.{}", parts[2], parts[1], parts[0])
    } else {
        day.to_string()
    }
}

fn reply_text_of_kind(kind: &str) -> &'static str {
    match kind {
        "access" => "replyAccess",
        "rectification" => "replyRectification",
        "erasure" => "replyErasure",
        "restriction" => "replyRestriction",
        "objection" => "replyObjection",
        "consent-withdrawal" => "replyConsentWithdrawal",
        _ => "replyAccess",
    }
}

fn activity_text(named: Option<&str>, free_text: &str) -> String {
    let mut parts = Vec::new();
    if let Some(n) = named.filter(|s| !s.is_empty()) {
        parts.push(n.to_string());
    }
    if !free_text.is_empty() {
        parts.push(free_text.to_string());
    }
    parts.join(": ")
}

fn text_blocks(text: &str) -> Vec<Block> {
    let mut out = Vec::new();
    for paragraph in text.split("\n\n") {
        let rows: Vec<&str> = paragraph.lines().collect();
        let non_empty: Vec<&str> = rows.iter().copied().filter(|r| !r.trim().is_empty()).collect();
        if non_empty.is_empty() {
            continue;
        }
        let bullets: Vec<&str> = non_empty.iter().copied().filter(|r| r.starts_with("- ")).collect();
        if !bullets.is_empty() && bullets.len() == non_empty.len() {
            out.push(Block::Bullets(
                bullets.into_iter().map(|b| b[2..].to_string()).collect(),
            ));
        } else {
            out.push(Block::Paragraph(paragraph.trim().to_string()));
        }
    }
    out
}

/// Nest `addMonthsToDate`: same day of month, clamped to the month's end.
fn add_months(date: &str, months: i32) -> Option<String> {
    let parts: Vec<&str> = date.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let y: i32 = parts[0].parse().ok()?;
    let m: i32 = parts[1].parse().ok()?;
    let d: u32 = parts[2].parse().ok()?;
    let total = y * 12 + (m - 1) + months;
    let ty = total.div_euclid(12);
    let tm = total.rem_euclid(12) + 1;
    let last = days_in_month(ty, tm as u32)?;
    let day = d.min(last);
    Some(format!("{ty:04}-{tm:02}-{day:02}"))
}

fn days_in_month(year: i32, month: u32) -> Option<u32> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
            29
        } else {
            28
        }),
        _ => None,
    }
}

fn area_label(area: &str) -> Value {
    if let Some((de, en)) = forga_core::modules_api::module_name(area) {
        json!({ "de": de, "en": en })
    } else if area == "core" {
        json!({ "de": "Benutzerkonto", "en": "User account" })
    } else {
        json!({ "de": "Sonstiges", "en": "Other" })
    }
}

fn conflict(code: &str) -> ForgaError {
    ForgaError::conflict(code)
}

fn is_open(status: &str) -> bool {
    OPEN.contains(&status)
}

fn assert_open(status: &str) -> ApiResult<()> {
    if is_open(status) {
        Ok(())
    } else {
        Err(conflict("privacy.requestClosed"))
    }
}

async fn person_departments(pool: &PgPool, person_id: &str) -> ApiResult<Vec<String>> {
    let Ok(id) = Uuid::parse_str(person_id) else {
        return Ok(Vec::new());
    };
    let row = sqlx::query(
        r#"select coalesce((select array_agg(distinct m.department_id::text) from masterdata.membership m
                            where m.person_id = p.id and m."from" <= current_date
                              and (m."to" is null or m."to" >= current_date)), '{}') as department_ids
           from masterdata.person p where p.id = $1"#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| r.get("department_ids")).unwrap_or_default())
}

async fn person_known(pool: &PgPool, id: &str) -> ApiResult<bool> {
    let Ok(uuid) = Uuid::parse_str(id) else {
        return Ok(false);
    };
    let found: Option<Uuid> = sqlx::query_scalar("select id from masterdata.person where id = $1")
        .bind(uuid)
        .fetch_optional(pool)
        .await?;
    Ok(found.is_some())
}

async fn load(pool: &PgPool, id: &str) -> ApiResult<sqlx::postgres::PgRow> {
    if !is_uuid(id) {
        return Err(not_found("privacy.requestUnknown"));
    }
    sqlx::query(sqlx::AssertSqlSafe(format!("select {COLUMNS} from privacy.request where id = $1")))
        .bind(Uuid::parse_str(id).unwrap())
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| not_found("privacy.requestUnknown"))
}

fn rectification_dto(stored: &Value, users: &std::collections::HashMap<String, String>) -> Value {
    let area = stored.get("area").and_then(Value::as_str).unwrap_or("");
    let corrected_by = stored.get("correctedBy").and_then(Value::as_str);
    json!({
        "area": area,
        "areaLabel": area_label(area),
        "wrong": stored.get("wrong").and_then(Value::as_str).unwrap_or(""),
        "correct": stored.get("correct").and_then(Value::as_str).unwrap_or(""),
        "correctedAt": stored.get("correctedAt").cloned().unwrap_or(Value::Null),
        "correctedByName": corrected_by.and_then(|id| users.get(id).cloned()),
    })
}

async fn display_names(pool: &PgPool, ids: &[String]) -> ApiResult<std::collections::HashMap<String, String>> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows = sqlx::query(r#"select id::text as id, display_name from core."user" where id::text = any($1)"#)
        .bind(ids)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get::<String, _>("id"), r.get::<String, _>("display_name")))
        .collect())
}

async fn person_names(pool: &PgPool, ids: &[String]) -> ApiResult<std::collections::HashMap<String, String>> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows = sqlx::query(
        r#"select id::text as id, last_name, first_name from masterdata.person where id::text = any($1)"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.get::<String, _>("id"),
                format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
            )
        })
        .collect())
}

async fn to_dto(pool: &PgPool, row: &sqlx::postgres::PgRow) -> ApiResult<Value> {
    to_dtos(pool, std::slice::from_ref(row)).await.map(|mut v| v.remove(0))
}

async fn to_dtos(pool: &PgPool, rows: &[sqlx::postgres::PgRow]) -> ApiResult<Vec<Value>> {
    let mut person_ids = Vec::new();
    let mut user_ids = Vec::new();
    for r in rows {
        if let Some(pid) = r.get::<Option<String>, _>("person_id") {
            if !person_ids.contains(&pid) {
                person_ids.push(pid);
            }
        }
        for key in ["assignee_id", "created_by"] {
            if let Some(uid) = r.get::<Option<String>, _>(key) {
                if !user_ids.contains(&uid) {
                    user_ids.push(uid);
                }
            }
        }
        if let Some(rect) = r.get::<Option<Value>, _>("rectification") {
            if let Some(by) = rect.get("correctedBy").and_then(Value::as_str) {
                let by = by.to_string();
                if !user_ids.contains(&by) {
                    user_ids.push(by);
                }
            }
        }
    }
    let persons = person_names(pool, &person_ids).await?;
    let users = display_names(pool, &user_ids).await?;
    Ok(rows
        .iter()
        .map(|r| {
            let person_id: Option<String> = r.get("person_id");
            let extended_until: Option<String> = r.get("extended_until");
            let due_on: String = r.get("due_on");
            let deadline = extended_until.clone().unwrap_or_else(|| due_on.clone());
            let assignee_id: Option<String> = r.get("assignee_id");
            let created_by: Option<String> = r.get("created_by");
            let rectification: Option<Value> = r.get("rectification");
            let created: DateTime<Utc> = r.get("created_at");
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "personId": person_id,
                "thirdParty": r.get::<Option<Value>, _>("third_party"),
                "personName": person_id.as_ref().and_then(|id| persons.get(id).cloned()),
                "kind": r.get::<String, _>("kind"),
                "receivedOn": r.get::<String, _>("received_on"),
                "channel": r.get::<String, _>("channel"),
                "identityChecked": r.get::<bool, _>("identity_checked"),
                "identityNote": r.get::<String, _>("identity_note"),
                "content": r.get::<String, _>("content"),
                "language": r.get::<String, _>("language"),
                "activityKey": r.get::<Option<String>, _>("activity_key"),
                "activityName": activity_name_json(r.get::<Option<String>, _>("activity_key").as_deref()),
                "activity": r.get::<String, _>("activity"),
                "dueOn": due_on,
                "extendedUntil": extended_until,
                "extensionReason": r.get::<String, _>("extension_reason"),
                "extensionNotifiedOn": r.get::<Option<String>, _>("extension_notified_on"),
                "deadline": deadline,
                "status": r.get::<String, _>("status"),
                "closedOn": r.get::<Option<String>, _>("closed_on"),
                "rejectionReason": r.get::<String, _>("rejection_reason"),
                "assigneeId": assignee_id,
                "assigneeName": assignee_id.as_ref().and_then(|id| users.get(id).cloned()),
                "notes": r.get::<String, _>("notes"),
                "recipients": r.get::<Value, _>("recipients"),
                "accessReportDocumentId": r.get::<Option<String>, _>("access_report_document_id"),
                "rectification": rectification.as_ref().map(|s| rectification_dto(s, &users)),
                "erasure": r.get::<Option<Value>, _>("erasure"),
                "createdAt": iso(created),
                "createdByName": created_by.as_ref().and_then(|id| users.get(id).cloned()),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListQuery {
    state: Option<String>,
    person_id: Option<String>,
}

async fn list(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Query(q): Query<ListQuery>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let person_id = q.person_id.filter(|id| is_uuid(id));
    let rows = match q.state.as_deref() {
        Some("open") => {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "select {COLUMNS} from privacy.request
                 where status = any($1) and ($2::text is null or person_id = $2)
                 order by received_on desc, created_at desc"
            )))
            .bind(OPEN)
            .bind(person_id.as_deref())
            .fetch_all(&auth.db.pool)
            .await?
        }
        Some("closed") => {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "select {COLUMNS} from privacy.request
                 where status <> all($1) and ($2::text is null or person_id = $2)
                 order by received_on desc, created_at desc"
            )))
            .bind(OPEN)
            .bind(person_id.as_deref())
            .fetch_all(&auth.db.pool)
            .await?
        }
        _ => {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "select {COLUMNS} from privacy.request
                 where ($1::text is null or person_id = $1)
                 order by received_on desc, created_at desc"
            )))
            .bind(person_id.as_deref())
            .fetch_all(&auth.db.pool)
            .await?
        }
    };
    Ok(Json(json!(to_dtos(&auth.db.pool, &rows).await?)))
}

async fn get_one(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let row = load(&auth.db.pool, &id).await?;
    Ok(Json(to_dto(&auth.db.pool, &row).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateBody {
    person_id: Option<String>,
    third_party: Option<Value>,
    kind: Option<String>,
    received_on: Option<String>,
    channel: Option<String>,
    identity_checked: Option<bool>,
    identity_note: Option<String>,
    content: Option<String>,
    language: Option<String>,
    activity_key: Option<String>,
    activity: Option<String>,
    restrict: Option<bool>,
}

struct ParsedCreate {
    person_id: Option<String>,
    third_party: Option<Value>,
    kind: String,
    received_on: String,
    channel: String,
    identity_checked: bool,
    identity_note: String,
    content: String,
    language: String,
    activity_key: Option<String>,
    activity: String,
    restrict: bool,
    rectification: Option<Value>,
}

fn parse_third_party(value: Option<Value>) -> ApiResult<Option<Value>> {
    let Some(tp) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let name = tp
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if name.chars().count() < 2 || name.chars().count() > 200 {
        return Err(invalid("thirdParty.name", "Invalid string length"));
    }
    let note = text("thirdParty.note", tp.get("note").and_then(Value::as_str).unwrap_or(""), 500)?;
    Ok(Some(json!({ "name": name, "note": note })))
}

fn parse_create(body: CreateBody, rectification: Option<Value>) -> ApiResult<ParsedCreate> {
    let kind = body.kind.ok_or_else(|| invalid("kind", "Invalid input: expected string"))?;
    if !KINDS.contains(&kind.as_str()) {
        return Err(invalid("kind", "Invalid option"));
    }
    let person_id = body.person_id.filter(|s| !s.is_empty());
    if let Some(pid) = &person_id {
        if !is_uuid(pid) {
            return Err(invalid("personId", "Invalid UUID"));
        }
    }
    let third_party = parse_third_party(body.third_party)?;
    if person_id.is_none() == third_party.is_none() {
        return Err(bad("privacy.subjectRequired"));
    }
    if third_party.is_some() && !THIRD_PARTY_KINDS.contains(&kind.as_str()) {
        return Err(bad("privacy.kindNotForThirdParty"));
    }
    let received_on = body
        .received_on
        .ok_or_else(|| invalid("receivedOn", "Invalid input: expected string"))?;
    check_date("receivedOn", &received_on)?;
    if received_on.as_str() > berlin_today().as_str() {
        return Err(bad("privacy.receivedInFuture"));
    }
    let channel = body.channel.ok_or_else(|| invalid("channel", "Invalid input: expected string"))?;
    if !CHANNELS.contains(&channel.as_str()) {
        return Err(invalid("channel", "Invalid option"));
    }
    let language = body.language.unwrap_or_else(|| "de".into());
    if language != "de" && language != "en" {
        return Err(invalid("language", "Invalid option"));
    }
    let activity_key = body.activity_key.filter(|s| !s.is_empty());
    if let Some(key) = &activity_key {
        if key.chars().count() > 100 {
            return Err(invalid("activityKey", "Too big: expected string to have <=100 characters"));
        }
    }
    let restrict = body.restrict.unwrap_or(false);
    if restrict && (person_id.is_none() || !["objection", "restriction"].contains(&kind.as_str())) {
        return Err(bad("privacy.restrictNotForKind"));
    }
    Ok(ParsedCreate {
        person_id,
        third_party,
        kind,
        received_on,
        channel,
        identity_checked: body.identity_checked.unwrap_or(false),
        identity_note: text("identityNote", &body.identity_note.unwrap_or_default(), 500)?,
        content: text("content", &body.content.unwrap_or_default(), 5000)?,
        language,
        activity_key,
        activity: text("activity", &body.activity.unwrap_or_default(), 500)?,
        restrict,
        rectification,
    })
}

async fn insert_request(
    pool: &PgPool,
    input: &ParsedCreate,
    created_by: Option<&str>,
) -> ApiResult<Uuid> {
    let due_on = add_months(&input.received_on, 1).ok_or_else(|| bad("validation.failed"))?;
    let id = Uuid::now_v7();
    let actor = match created_by {
        Some(uid) => HistoryActor::user(uid),
        None => HistoryActor::system(),
    };
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"insert into privacy.request (
             id, person_id, third_party, kind, received_on, channel, identity_checked, identity_note,
             content, language, activity_key, activity, due_on, status, recipients, rectification,
             created_at, created_by, version
           ) values (
             $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, 'received', '[]'::jsonb, $14,
             now(), $15, 1
           )"#,
    )
    .bind(id)
    .bind(input.person_id.as_deref())
    .bind(&input.third_party)
    .bind(&input.kind)
    .bind(&input.received_on)
    .bind(&input.channel)
    .bind(input.identity_checked)
    .bind(&input.identity_note)
    .bind(&input.content)
    .bind(&input.language)
    .bind(input.activity_key.as_deref())
    .bind(&input.activity)
    .bind(&due_on)
    .bind(&input.rectification)
    .bind(created_by)
    .execute(&mut *tx)
    .await?;
    history::record_created(&mut tx, &actor, ENTITY, id, None, &[]).await?;
    tx.commit().await?;
    Ok(id)
}

async fn restrict_person(
    pool: &PgPool,
    user: &forga_core::auth::AuthedUser,
    person_id: &str,
    reason: &str,
    request_id: &str,
) -> ApiResult<bool> {
    if !person_known(pool, person_id).await? {
        return Ok(false);
    }
    let actor = HistoryActor::from(user);
    let mut tx = pool.begin().await?;
    let existing: Option<Uuid> =
        sqlx::query_scalar("select id from privacy.restriction where person_id = $1 for update")
            .bind(person_id)
            .fetch_optional(&mut *tx)
            .await?;
    match existing {
        Some(row_id) => {
            let before = history::load_fields(&mut tx, RESTRICTION_ENTITY, row_id, &[], &[])
                .await?
                .unwrap_or_default();
            sqlx::query(
                "update privacy.restriction set reason = $2, until = null, request_id = $3 where id = $1",
            )
            .bind(row_id)
            .bind(reason)
            .bind(request_id)
            .execute(&mut *tx)
            .await?;
            if history::record_updated(&mut tx, &actor, RESTRICTION_ENTITY, row_id, None, &before, &[]).await? {
                history::bump_version(&mut tx, RESTRICTION_ENTITY, row_id).await?;
            }
        }
        None => {
            let row_id = Uuid::now_v7();
            sqlx::query(
                r#"insert into privacy.restriction (id, person_id, restricted_at, reason, until, request_id)
                   values ($1, $2, now(), $3, null, $4)"#,
            )
            .bind(row_id)
            .bind(person_id)
            .bind(reason)
            .bind(request_id)
            .execute(&mut *tx)
            .await?;
            history::record_created(&mut tx, &actor, RESTRICTION_ENTITY, row_id, None, &[]).await?;
        }
    }
    tx.commit().await?;
    Ok(true)
}

async fn create(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let input = parse_create(parse_body(body)?, None)?;
    // Nest `assertActivity`: an objection refers to an activity of the register (core or an active module).
    if let Some(key) = &input.activity_key {
        if !is_active_key(&auth.db.pool, key).await? {
            return Err(bad("privacy.activityUnknown"));
        }
    }
    if let Some(pid) = &input.person_id {
        if !person_known(&auth.db.pool, pid).await? {
            return Err(bad("privacy.personUnknown"));
        }
    }
    let id = insert_request(&auth.db.pool, &input, Some(&user.id.to_string())).await?;
    let mut details = json!({
        "requestId": id.to_string(),
        "kind": input.kind,
        "channel": input.channel,
    });
    if let Some(pid) = &input.person_id {
        details["personId"] = json!(pid);
    } else {
        details["thirdParty"] = json!(true);
    }
    audit(
        &auth.db.pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.request-created",
        details,
    )
    .await?;
    if input.restrict {
        if let Some(pid) = &input.person_id {
            let reason = if input.kind == "objection" {
                "objection-pending"
            } else {
                "accuracy-contested"
            };
            if restrict_person(&auth.db.pool, &user, pid, reason, &id.to_string()).await? {
                audit(
                    &auth.db.pool,
                    Some(&user.id.to_string()),
                    user.impersonator_id().as_deref(),
                    "privacy.restricted",
                    json!({ "personId": pid, "reason": reason, "requestId": id.to_string() }),
                )
                .await?;
            }
        }
    }
    let row = load(&auth.db.pool, &id.to_string()).await?;
    Ok(Json(to_dto(&auth.db.pool, &row).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateBody {
    version: Option<i32>,
    status: Option<String>,
    assignee_id: Option<String>,
    identity_checked: Option<bool>,
    identity_note: Option<String>,
    content: Option<String>,
    notes: Option<String>,
    language: Option<String>,
    activity_key: Option<String>,
    activity: Option<String>,
}

async fn list_assignee_ids(auth: &AuthState) -> ApiResult<Vec<String>> {
    let users = sqlx::query(r#"select id from core."user" where active = true and technical = false"#)
        .fetch_all(&auth.db.pool)
        .await?;
    let mut result = Vec::new();
    for u in users {
        let id: Uuid = u.get("id");
        let perms = auth.held_permissions(id).await?;
        if matches!(perms.get(PRIVACY_MANAGE), Some(Value::String(s)) if s == "brigade") {
            result.push(id.to_string());
        }
    }
    Ok(result)
}

async fn update(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let input: UpdateBody = parse_body(body)?;
    let pool = &auth.db.pool;
    let existing = load(pool, &id).await?;
    let row_id: Uuid = existing.get("id");
    assert_version(existing.get("version"), input.version)?;
    let current_status: String = existing.get("status");
    assert_open(&current_status)?;
    let assignee_id = match &input.assignee_id {
        Some(a) if a.is_empty() => None,
        Some(a) => {
            if !is_uuid(a) {
                return Err(invalid("assigneeId", "Invalid UUID"));
            }
            Some(a.clone())
        }
        None => None,
    };
    if let Some(aid) = &assignee_id {
        let prev: Option<String> = existing.get("assignee_id");
        if prev.as_deref() != Some(aid.as_str()) && !list_assignee_ids(&auth).await?.contains(aid) {
            return Err(bad("privacy.assigneeWithoutPermission"));
        }
    }
    let language = input.language.unwrap_or_else(|| existing.get("language"));
    if language != "de" && language != "en" {
        return Err(invalid("language", "Invalid option"));
    }
    let identity_checked = input
        .identity_checked
        .ok_or_else(|| invalid("identityChecked", "Invalid input: expected boolean"))?;
    let identity_note = text("identityNote", &input.identity_note.unwrap_or_default(), 500)?;
    let content = text("content", &input.content.unwrap_or_default(), 5000)?;
    let notes = text("notes", &input.notes.unwrap_or_default(), 10_000)?;
    let activity_key = input.activity_key.filter(|s| !s.is_empty());
    if let Some(key) = &activity_key {
        if key.chars().count() > 100 {
            return Err(invalid("activityKey", "Too big: expected string to have <=100 characters"));
        }
    }
    let activity = text("activity", &input.activity.unwrap_or_default(), 500)?;
    let status = if current_status != "extended" {
        match input.status.as_deref() {
            Some("received") | Some("in-review") => input.status.unwrap(),
            Some(_) => return Err(invalid("status", "Invalid option")),
            None => current_status.clone(),
        }
    } else {
        current_status.clone()
    };
    let changed_status = status != current_status;
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, ENTITY, row_id, &[], &[])
        .await?
        .unwrap_or_default();
    sqlx::query(
        r#"update privacy.request set
             status = $2, assignee_id = $3, identity_checked = $4, identity_note = $5, content = $6,
             notes = $7, language = $8, activity_key = $9, activity = $10
           where id = $1"#,
    )
    .bind(row_id)
    .bind(&status)
    .bind(assignee_id.as_deref())
    .bind(identity_checked)
    .bind(&identity_note)
    .bind(&content)
    .bind(&notes)
    .bind(&language)
    .bind(activity_key.as_deref())
    .bind(&activity)
    .execute(&mut *tx)
    .await?;
    if history::record_updated(&mut tx, &actor, ENTITY, row_id, None, &before, &[]).await? {
        history::bump_version(&mut tx, ENTITY, row_id).await?;
    }
    tx.commit().await?;
    if changed_status {
        audit(
            pool,
            Some(&user.id.to_string()),
            user.impersonator_id().as_deref(),
            "privacy.request-status-changed",
            json!({
                "requestId": id,
                "personId": existing.get::<Option<String>, _>("person_id"),
                "status": status,
            }),
        )
        .await?;
    }
    let row = load(pool, &id).await?;
    Ok(Json(to_dto(pool, &row).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExtensionBody {
    version: Option<i32>,
    months: Option<i32>,
    reason: Option<String>,
}

async fn extend(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let input: ExtensionBody = parse_body(body)?;
    let months = input.months.ok_or_else(|| invalid("months", "Invalid input: expected number"))?;
    if months != 1 && months != 2 {
        return Err(invalid("months", "Invalid option"));
    }
    let reason = text("reason", &input.reason.unwrap_or_default(), 2000)?;
    if reason.chars().count() < 10 {
        return Err(invalid("reason", "Too small: expected string to have >=10 characters"));
    }
    let pool = &auth.db.pool;
    let existing = load(pool, &id).await?;
    let row_id: Uuid = existing.get("id");
    assert_version(existing.get("version"), input.version)?;
    assert_open(&existing.get::<String, _>("status"))?;
    if existing.get::<Option<String>, _>("extended_until").is_some() {
        return Err(conflict("privacy.alreadyExtended"));
    }
    let due_on: String = existing.get("due_on");
    if due_on.as_str() < berlin_today().as_str() {
        return Err(bad("privacy.deadlinePassed"));
    }
    let until = add_months(&due_on, months).ok_or_else(|| bad("validation.failed"))?;
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, ENTITY, row_id, &[], &[])
        .await?
        .unwrap_or_default();
    sqlx::query(
        "update privacy.request set status = 'extended', extended_until = $2, extension_reason = $3 where id = $1",
    )
    .bind(row_id)
    .bind(&until)
    .bind(&reason)
    .execute(&mut *tx)
    .await?;
    if history::record_updated(&mut tx, &actor, ENTITY, row_id, None, &before, &[]).await? {
        history::bump_version(&mut tx, ENTITY, row_id).await?;
    }
    tx.commit().await?;
    audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.request-extended",
        json!({
            "requestId": id,
            "personId": existing.get::<Option<String>, _>("person_id"),
            "until": until,
            "reason": reason,
        }),
    )
    .await?;
    let row = load(pool, &id).await?;
    Ok(Json(to_dto(pool, &row).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExtensionNotifiedBody {
    version: Option<i32>,
    notified_on: Option<String>,
}

async fn extension_notified(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let input: ExtensionNotifiedBody = parse_body(body)?;
    let notified_on = input
        .notified_on
        .ok_or_else(|| invalid("notifiedOn", "Invalid input: expected string"))?;
    check_date("notifiedOn", &notified_on)?;
    let pool = &auth.db.pool;
    let existing = load(pool, &id).await?;
    let row_id: Uuid = existing.get("id");
    assert_version(existing.get("version"), input.version)?;
    if existing.get::<Option<String>, _>("extended_until").is_none() {
        return Err(bad("privacy.notExtended"));
    }
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, ENTITY, row_id, &[], &[])
        .await?
        .unwrap_or_default();
    sqlx::query("update privacy.request set extension_notified_on = $2 where id = $1")
        .bind(row_id)
        .bind(&notified_on)
        .execute(&mut *tx)
        .await?;
    if history::record_updated(&mut tx, &actor, ENTITY, row_id, None, &before, &[]).await? {
        history::bump_version(&mut tx, ENTITY, row_id).await?;
    }
    tx.commit().await?;
    let row = load(pool, &id).await?;
    Ok(Json(to_dto(pool, &row).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CloseBody {
    version: Option<i32>,
    outcome: Option<String>,
    closed_on: Option<String>,
    reason: Option<String>,
}

async fn close(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let input: CloseBody = parse_body(body)?;
    let outcome = input.outcome.ok_or_else(|| invalid("outcome", "Invalid input: expected string"))?;
    if outcome != "done" && outcome != "rejected" {
        return Err(invalid("outcome", "Invalid option"));
    }
    let closed_on = input
        .closed_on
        .ok_or_else(|| invalid("closedOn", "Invalid input: expected string"))?;
    check_date("closedOn", &closed_on)?;
    let reason = text("reason", &input.reason.unwrap_or_default(), 2000)?;
    if outcome == "rejected" && reason.chars().count() < 10 {
        return Err(invalid("reason", "Too small: expected string to have >=10 characters"));
    }
    let pool = &auth.db.pool;
    let existing = load(pool, &id).await?;
    let row_id: Uuid = existing.get("id");
    assert_version(existing.get("version"), input.version)?;
    assert_open(&existing.get::<String, _>("status"))?;
    let received_on: String = existing.get("received_on");
    if closed_on.as_str() < received_on.as_str() {
        return Err(bad("privacy.closedBeforeReceived"));
    }
    let rejection = if outcome == "rejected" { reason.clone() } else { String::new() };
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, ENTITY, row_id, &[], &[])
        .await?
        .unwrap_or_default();
    sqlx::query(
        "update privacy.request set status = $2, closed_on = $3, rejection_reason = $4 where id = $1",
    )
    .bind(row_id)
    .bind(&outcome)
    .bind(&closed_on)
    .bind(&rejection)
    .execute(&mut *tx)
    .await?;
    if history::record_updated(&mut tx, &actor, ENTITY, row_id, None, &before, &[]).await? {
        history::bump_version(&mut tx, ENTITY, row_id).await?;
    }
    tx.commit().await?;
    let mut details = json!({
        "requestId": id,
        "personId": existing.get::<Option<String>, _>("person_id"),
        "status": outcome,
    });
    if outcome == "rejected" {
        details["reason"] = json!(reason);
    }
    audit(pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "privacy.request-closed", details).await?;
    let row = load(pool, &id).await?;
    Ok(Json(to_dto(pool, &row).await?))
}

#[derive(Deserialize)]
struct VersionBody {
    version: Option<i32>,
}

async fn reopen(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let input: VersionBody = parse_body(body).unwrap_or(VersionBody { version: None });
    let pool = &auth.db.pool;
    let existing = load(pool, &id).await?;
    let row_id: Uuid = existing.get("id");
    assert_version(existing.get("version"), input.version)?;
    let status: String = existing.get("status");
    if is_open(&status) {
        return Err(conflict("privacy.requestOpen"));
    }
    let new_status = if existing.get::<Option<String>, _>("extended_until").is_some() {
        "extended"
    } else {
        "in-review"
    };
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, ENTITY, row_id, &[], &[])
        .await?
        .unwrap_or_default();
    sqlx::query(
        "update privacy.request set status = $2, closed_on = null, rejection_reason = '' where id = $1",
    )
    .bind(row_id)
    .bind(new_status)
    .execute(&mut *tx)
    .await?;
    if history::record_updated(&mut tx, &actor, ENTITY, row_id, None, &before, &[]).await? {
        history::bump_version(&mut tx, ENTITY, row_id).await?;
    }
    tx.commit().await?;
    audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.request-reopened",
        json!({ "requestId": id, "personId": existing.get::<Option<String>, _>("person_id") }),
    )
    .await?;
    let row = load(pool, &id).await?;
    Ok(Json(to_dto(pool, &row).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecipientsBody {
    version: Option<i32>,
    recipients: Option<Vec<RecipientItem>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecipientItem {
    id: String,
    name: String,
    notified_on: String,
}

async fn recipients(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let input: RecipientsBody = parse_body(body)?;
    let items = input.recipients.unwrap_or_default();
    if items.len() > 50 {
        return Err(invalid("recipients", "Too big: expected array to have <=50 items"));
    }
    let mut recipients = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if item.id.is_empty() || item.id.chars().count() > 100 {
            return Err(invalid(&format!("recipients.{i}.id"), "Invalid string length"));
        }
        let name = text(&format!("recipients.{i}.name"), &item.name, 200)?;
        if name.is_empty() {
            return Err(invalid(&format!("recipients.{i}.name"), "Too small"));
        }
        check_date(&format!("recipients.{i}.notifiedOn"), &item.notified_on)?;
        recipients.push(json!({ "id": item.id, "name": name, "notifiedOn": item.notified_on }));
    }
    let pool = &auth.db.pool;
    let existing = load(pool, &id).await?;
    let row_id: Uuid = existing.get("id");
    assert_version(existing.get("version"), input.version)?;
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, ENTITY, row_id, &[], &[])
        .await?
        .unwrap_or_default();
    sqlx::query("update privacy.request set recipients = $2 where id = $1")
        .bind(row_id)
        .bind(json!(recipients))
        .execute(&mut *tx)
        .await?;
    if history::record_updated(&mut tx, &actor, ENTITY, row_id, None, &before, &[]).await? {
        history::bump_version(&mut tx, ENTITY, row_id).await?;
    }
    tx.commit().await?;
    let names: Vec<&str> = recipients
        .iter()
        .filter_map(|r| r.get("name").and_then(Value::as_str))
        .collect();
    audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.recipients-notified",
        json!({
            "requestId": id,
            "personId": existing.get::<Option<String>, _>("person_id"),
            "recipients": names,
        }),
    )
    .await?;
    let row = load(pool, &id).await?;
    Ok(Json(to_dto(pool, &row).await?))
}

async fn reply_pdf(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let pool = &auth.db.pool;
    let row = load(pool, &id).await?;
    let kind: String = row.get("kind");
    let status: String = row.get("status");
    let language_stored: String = row.get("language");
    let received_on: String = row.get("received_on");
    let due_on: String = row.get("due_on");
    let extended_until: Option<String> = row.get("extended_until");
    let extension_reason: String = row.get("extension_reason");
    let rejection_reason: String = row.get("rejection_reason");
    let activity_key: Option<String> = row.get("activity_key");
    let activity_free: String = row.get("activity");
    let person_id: Option<String> = row.get("person_id");
    let third_party: Option<Value> = row.get("third_party");

    let text_key = if let Some(text) = q.get("text") {
        if !text.starts_with("reply") || !crate::notice::is_text_key(text) {
            return Err(bad("privacy.noReplyText"));
        }
        text.clone()
    } else if status == "rejected" {
        "replyRejection".into()
    } else {
        reply_text_of_kind(&kind).into()
    };
    let lang = match q.get("language").map(String::as_str) {
        Some("en") | Some("de") => q.get("language").unwrap().clone(),
        _ => language_stored,
    };

    let brigade = setting_value(pool, "brigade").await?;
    let brigade_label = brigade.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let brigade_city = brigade.get("city").and_then(Value::as_str).unwrap_or("").to_string();
    let contacts = privacy_contacts(pool).await?;
    let texts = privacy_texts(pool).await?;
    let person = if let Some(pid) = person_id.as_deref() {
        load_person_address(pool, pid).await?
    } else {
        None
    };
    let full_name = if let Some(p) = &person {
        format!("{} {}", p.first_name, p.last_name)
    } else {
        third_party
            .as_ref()
            .and_then(|t| t.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let (kind_de, kind_en) = kind_label(&kind);
    let kind_label = if lang == "en" { kind_en } else { kind_de };
    let today = berlin_today();
    let authority = {
        let a = contacts.get("authority").cloned().unwrap_or(json!({}));
        [
            a.get("name").and_then(Value::as_str).unwrap_or(""),
            a.get("address").and_then(Value::as_str).unwrap_or(""),
            a.get("website").and_then(Value::as_str).unwrap_or(""),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
    };
    let activity_named = activity_name_for(activity_key.as_deref(), &lang);
    let activity = activity_text(activity_named.as_deref(), &activity_free);
    let reason = if status == "rejected" {
        rejection_reason.as_str()
    } else {
        extension_reason.as_str()
    };
    let received_fmt = format_day(&received_on, &lang);
    let due_fmt = format_day(&due_on, &lang);
    let extended_fmt = format_day(extended_until.as_deref().unwrap_or(""), &lang);
    let today_fmt = format_day(&today, &lang);
    let values = [
        ("brigade", brigade_label.as_str()),
        ("name", full_name.as_str()),
        ("receivedOn", received_fmt.as_str()),
        ("dueOn", due_fmt.as_str()),
        ("extendedUntil", extended_fmt.as_str()),
        ("kind", kind_label),
        ("activity", activity.as_str()),
        ("reason", reason),
        ("authority", authority.as_str()),
        ("today", today_fmt.as_str()),
    ];

    let block = texts.get(&text_key).cloned().unwrap_or(json!({}));
    let body_text = block
        .get("text")
        .and_then(|t| t.get(&lang))
        .and_then(Value::as_str)
        .unwrap_or("");
    let filled = fill_placeholders(body_text, &values);
    let title = if lang == "en" {
        "Your data protection request"
    } else {
        "Ihre Anfrage zum Datenschutz"
    };
    let place_date = if brigade_city.is_empty() {
        today_fmt.clone()
    } else {
        format!("{brigade_city}, {today_fmt}")
    };
    let received_label = if lang == "en" { "received on" } else { "eingegangen am" };
    let mut blocks = Vec::new();
    let mut address_lines = vec![full_name.clone()];
    if let Some(p) = &person {
        if !p.street.is_empty() {
            address_lines.push(p.street.clone());
        }
        let city_line = [p.postal_code.as_str(), p.city.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !city_line.is_empty() {
            address_lines.push(city_line);
        }
    }
    blocks.push(Block::Lines(address_lines));
    blocks.push(Block::Right(place_date));
    blocks.push(Block::BoldParagraph(format!(
        "{title}: {kind_label} ({received_label} {received_fmt})"
    )));
    blocks.extend(text_blocks(&filled));
    if block.get("reviewedAt").map(|v| v.is_null()).unwrap_or(true) {
        blocks.push(Block::Small(
            if lang == "en" {
                "Template – review with the data protection officer before sending"
            } else {
                "Vorlage – vor dem Versand mit dem Datenschutzbeauftragten prüfen"
            }
            .into(),
        ));
    }

    let pdf = documents::render_letter_pdf(&LetterOptions {
        title: title.into(),
        brigade: brigade_label,
        language: lang.clone(),
        date_label: today_fmt,
        blocks,
        attachments: vec![],
    });
    audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.reply-created",
        json!({ "requestId": id, "personId": person_id, "text": text_key }),
    )
    .await?;
    let filename = format!(
        "{}-{received_on}.pdf",
        if lang == "de" { "antwort" } else { "reply" }
    );
    Ok(documents::file_response(
        pdf,
        documents::PDF_CONTENT_TYPE,
        &filename,
        true,
    ))
}

struct PersonAddress {
    first_name: String,
    last_name: String,
    street: String,
    postal_code: String,
    city: String,
}

async fn load_person_address(pool: &PgPool, id: &str) -> ApiResult<Option<PersonAddress>> {
    let Ok(uuid) = Uuid::parse_str(id) else {
        return Ok(None);
    };
    let row = sqlx::query(
        r#"select first_name, last_name, street, postal_code, city
           from masterdata.person where id = $1"#,
    )
    .bind(uuid)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| PersonAddress {
        first_name: r.get("first_name"),
        last_name: r.get("last_name"),
        street: r.get("street"),
        postal_code: r.get("postal_code"),
        city: r.get("city"),
    }))
}

fn comparable_name(name: &str) -> String {
    name.trim().split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

async fn erasure_person(pool: &PgPool, row: &sqlx::postgres::PgRow) -> ApiResult<(String, String)> {
    if row.get::<String, _>("kind") != "erasure" {
        return Err(bad("privacy.notErasure"));
    }
    let person_id = row
        .get::<Option<String>, _>("person_id")
        .ok_or_else(|| bad("privacy.erasureThirdParty"))?;
    let person = sqlx::query("select first_name, last_name from masterdata.person where id::text = $1")
        .bind(&person_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| bad("privacy.personUnknown"))?;
    let name = format!("{} {}", person.get::<String, _>("first_name"), person.get::<String, _>("last_name"));
    Ok((person_id, name))
}

fn erasure_check_dto(person_name: &str, areas: &[person_data::ErasureArea], executed: Option<Value>) -> Value {
    json!({
        "personName": person_name,
        "areas": areas.iter().map(person_data::ErasureArea::to_json).collect::<Vec<_>>(),
        "restrictUntil": person_data::restriction_end(areas),
        "executed": executed,
    })
}

async fn erasure_check(
    State(auth): State<AuthState>,
    jar: CookieJar, headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let row = load(&auth.db.pool, &id).await?;
    let (person_id, name) = erasure_person(&auth.db.pool, &row).await?;
    let ctx = person_data::erasure_context(&auth.db.pool).await?;
    let areas = person_data::erasure(&auth.db.pool, &person_id, &ctx).await?;
    Ok(Json(erasure_check_dto(&name, &areas, row.get("erasure"))))
}

/// Nest `PersonPrivacyService.restrict` via erasure keep-path: create/assign + flush → HistorySubscriber.
async fn apply_retention_restriction(
    pool: &PgPool,
    actor: &HistoryActor,
    person_id: &str,
    until: Option<&str>,
    request_id: &str,
) -> ApiResult<bool> {
    let mut tx = pool.begin().await?;
    let existing: Option<Uuid> = sqlx::query_scalar("select id from privacy.restriction where person_id = $1 for update")
        .bind(person_id)
        .fetch_optional(&mut *tx)
        .await?;
    if let Some(id) = existing {
        let before = history::load_fields(&mut *tx, RESTRICTION_ENTITY, id, &[], &[])
            .await?
            .unwrap_or_default();
        sqlx::query("update privacy.restriction set reason = 'retention', until = $2::date, request_id = $3 where id = $1")
            .bind(id)
            .bind(until)
            .bind(request_id)
            .execute(&mut *tx)
            .await?;
        if history::record_updated(&mut *tx, actor, RESTRICTION_ENTITY, id, None, &before, &[]).await? {
            history::bump_version(&mut *tx, "privacy.restriction", id).await?;
        }
    } else {
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into privacy.restriction (id, person_id, restricted_at, reason, until, request_id)
               values ($1, $2, now(), 'retention', $3::date, $4)"#,
        )
        .bind(id)
        .bind(person_id)
        .bind(until)
        .bind(request_id)
        .execute(&mut *tx)
        .await?;
        history::record_created(&mut *tx, actor, RESTRICTION_ENTITY, id, None, &[]).await?;
    }
    tx.commit().await?;
    Ok(true)
}

async fn erasure_execute(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let row = load(&auth.db.pool, &id).await?;
    let (person_id, name) = erasure_person(&auth.db.pool, &row).await?;
    assert_open(&row.get::<String, _>("status"))?;
    if row.get::<Option<Value>, _>("erasure").is_some() {
        return Err(conflict("privacy.erasureExecuted"));
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Confirm {
        confirm_name: Option<String>,
    }
    let input: Confirm = parse_body(body)?;
    let confirm = input.confirm_name.unwrap_or_default();
    if comparable_name(&confirm) != comparable_name(&name) {
        return Err(bad("privacy.erasureConfirmation"));
    }
    let ctx = person_data::erasure_context(&auth.db.pool).await?;
    let areas = person_data::erasure(&auth.db.pool, &person_id, &ctx).await?;
    let _ = person_data::erase(&auth.db.pool, &person_id, &ctx).await?;
    let kept: Vec<_> = areas.iter().filter(|a| a.outcome == ErasureOutcome::Keep).collect();
    let restricted_until = person_data::restriction_end(&areas);
    if !kept.is_empty() {
        let actor = HistoryActor::from(&user);
        apply_retention_restriction(
            &auth.db.pool,
            &actor,
            &person_id,
            restricted_until.as_deref(),
            &id,
        )
        .await?;
        audit(
            &auth.db.pool,
            Some(&user.id.to_string()),
            user.impersonator_id().as_deref(),
            "privacy.restricted",
            json!({ "personId": person_id, "reason": "retention", "requestId": id }),
        )
        .await?;
    }
    let execution = json!({
        "executedAt": iso(Utc::now()),
        "deleted": areas.iter().filter(|a| a.outcome == ErasureOutcome::Delete).count(),
        "anonymized": areas.iter().filter(|a| a.outcome == ErasureOutcome::Anonymize).count(),
        "kept": kept.len(),
        "restrictedUntil": restricted_until,
    });
    sqlx::query("update privacy.request set erasure = $2 where id::text = $1")
        .bind(&id)
        .bind(&execution)
        .execute(&auth.db.pool)
        .await?;
    let records: Value = areas
        .iter()
        .map(|a| (a.key.clone(), json!(a.count)))
        .collect::<serde_json::Map<_, _>>()
        .into();
    audit(
        &auth.db.pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.erasure-executed",
        json!({
            "requestId": id,
            "personId": person_id,
            "deleted": execution["deleted"],
            "anonymized": execution["anonymized"],
            "kept": execution["kept"],
            "records": records,
        }),
    )
    .await?;
    Ok(Json(erasure_check_dto(&name, &areas, Some(execution))))
}

async fn assignees(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let users = sqlx::query(
        r#"select id, display_name from core."user"
           where active = true and technical = false
           order by display_name asc"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let mut result = Vec::new();
    for u in users {
        let id: Uuid = u.get("id");
        let perms = auth.held_permissions(id).await?;
        if matches!(perms.get(PRIVACY_MANAGE), Some(Value::String(s)) if s == "brigade") {
            result.push(json!({
                "id": id.to_string(),
                "displayName": u.get::<String, _>("display_name"),
            }));
        }
    }
    Ok(Json(json!(result)))
}

async fn person_privacy(
    State(auth): State<AuthState>,
    jar: CookieJar, headers: HeaderMap,
    Path(person_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    if !is_uuid(&person_id) {
        return Err(bad("validation.failed"));
    }
    let pool = &auth.db.pool;
    let requests = sqlx::query(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from privacy.request where person_id = $1 order by received_on desc, created_at desc"
    )))
    .bind(&person_id)
    .fetch_all(pool)
    .await?;
    let linked_user: Option<(String,)> = sqlx::query_as(r#"select id::text from core."user" where person_id = $1"#)
        .bind(&person_id)
        .fetch_optional(pool)
        .await?;
    let notice = if let Some((uid,)) = linked_user {
        let ack = sqlx::query(
            "select version, acknowledged_at from privacy.notice_acknowledgement where user_id = $1",
        )
        .bind(&uid)
        .fetch_optional(pool)
        .await?;
        Some(json!({
            "version": ack.as_ref().map(|a| a.get::<i32, _>("version")),
            "acknowledgedAt": ack.map(|a| iso(a.get::<DateTime<Utc>, _>("acknowledged_at"))),
        }))
    } else {
        None
    };
    let restriction = sqlx::query(
        "select restricted_at, reason, until::text as until_text, request_id from privacy.restriction where person_id = $1",
    )
    .bind(&person_id)
    .fetch_optional(pool)
    .await?
    .map(|r| {
        json!({
            "restrictedAt": iso(r.get("restricted_at")),
            "reason": r.get::<String, _>("reason"),
            "until": r.get::<Option<String>, _>("until_text"),
            "requestId": r.get::<Option<String>, _>("request_id"),
        })
    });
    let information = sqlx::query(
        "select informed_on::text as informed_on, via from privacy.information where person_id = $1",
    )
    .bind(&person_id)
    .fetch_optional(pool)
    .await?
    .map(|r| {
        json!({
            "informedOn": r.get::<String, _>("informed_on"),
            "via": r.get::<String, _>("via"),
        })
    });
    Ok(Json(json!({
        "requests": to_dtos(pool, &requests).await?,
        "notice": notice,
        "restriction": restriction,
        "information": information,
    })))
}

async fn setting(pool: &PgPool, section: &str) -> ApiResult<Value> {
    let stored: Option<Value> =
        sqlx::query_scalar("select value from core.setting where section = $1")
            .bind(section)
            .fetch_optional(pool)
            .await?;
    Ok(stored.unwrap_or(json!({})))
}

async fn me(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let pool = &auth.db.pool;
    let contacts = setting(pool, "privacy.contacts").await?;
    let self_service = setting(pool, "privacy.selfServiceAccess").await?;
    let mode = self_service
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("request");
    let contact = self_service
        .get("contact")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let dpo = contacts.get("dpo").cloned().unwrap_or(json!({}));
    let current_version: i32 = sqlx::query_scalar(
        "select coalesce((select version from privacy.notice order by version desc limit 1), 0)",
    )
    .fetch_one(pool)
    .await?;
    let ack = sqlx::query(
        "select version, acknowledged_at from privacy.notice_acknowledgement where user_id = $1",
    )
    .bind(user.id.to_string())
    .fetch_optional(pool)
    .await?;
    let requests = if let Some(pid) = &user.person_id {
        let rows = sqlx::query(
            r#"select id, kind, received_on, status, due_on, extended_until, closed_on, rectification
               from privacy.request where person_id = $1
               order by received_on desc, created_at desc"#,
        )
        .bind(pid)
        .fetch_all(pool)
        .await?;
        rows.into_iter()
            .map(|r| {
                let extended: Option<String> = r.get("extended_until");
                let due: String = r.get("due_on");
                let rect: Option<Value> = r.get("rectification");
                json!({
                    "id": r.get::<Uuid, _>("id").to_string(),
                    "kind": r.get::<String, _>("kind"),
                    "receivedOn": r.get::<String, _>("received_on"),
                    "status": r.get::<String, _>("status"),
                    "deadline": extended.unwrap_or(due),
                    "closedOn": r.get::<Option<String>, _>("closed_on"),
                    "rectification": rect.map(|s| json!({
                        "areaLabel": area_label(s.get("area").and_then(Value::as_str).unwrap_or("")),
                        "wrong": s.get("wrong").and_then(Value::as_str).unwrap_or(""),
                    })),
                })
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    Ok(Json(json!({
        "requests": requests,
        "selfService": { "mode": mode, "contact": contact },
        "dpo": {
            "name": dpo.get("name").and_then(Value::as_str).unwrap_or(""),
            "email": dpo.get("email").and_then(Value::as_str).unwrap_or(""),
            "phone": dpo.get("phone").and_then(Value::as_str).unwrap_or(""),
        },
        "notice": {
            "version": current_version,
            "acknowledgedVersion": ack.as_ref().map(|a| a.get::<i32, _>("version")),
            "acknowledgedAt": ack.map(|a| iso(a.get::<DateTime<Utc>, _>("acknowledged_at"))),
        },
    })))
}

fn own_session_only(user: &forga_core::auth::AuthedUser) -> ApiResult<()> {
    if user.impersonator.is_some() {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "privacy.ownRequestOnly"));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MyAccessBody {
    language: Option<String>,
}

async fn me_request_access(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    own_session_only(&user)?;
    let person_id = user
        .person_id
        .clone()
        .ok_or_else(|| bad("privacy.noPerson"))?;
    let input: MyAccessBody = parse_body(body).unwrap_or(MyAccessBody { language: None });
    let language = input.language.unwrap_or_else(|| user.language.clone());
    if language != "de" && language != "en" {
        return Err(invalid("language", "Invalid option"));
    }
    let pool = &auth.db.pool;
    let open_count: i64 = sqlx::query_scalar(
        "select count(*) from privacy.request where person_id = $1 and kind = 'access' and status = any($2)",
    )
    .bind(&person_id)
    .bind(OPEN)
    .fetch_one(pool)
    .await?;
    if open_count > 0 {
        return Err(conflict("privacy.requestOpen"));
    }
    let self_service = setting(pool, "privacy.selfServiceAccess").await?;
    let instant = self_service.get("mode").and_then(Value::as_str) == Some("instant");
    if instant {
        let since = Utc::now() - Duration::days(1);
        let today_count: i64 = sqlx::query_scalar(
            r#"select count(*) from privacy.document
               where person_id = $1 and created_by = $2 and status <> 'failed' and created_at > $3"#,
        )
        .bind(&person_id)
        .bind(user.id.to_string())
        .bind(since)
        .fetch_one(pool)
        .await?;
        if today_count > 0 {
            return Err(conflict("privacy.accessReportToday"));
        }
    }
    let parsed = ParsedCreate {
        person_id: Some(person_id.clone()),
        third_party: None,
        kind: "access".into(),
        received_on: berlin_today(),
        channel: "my-area".into(),
        identity_checked: true,
        identity_note: String::new(),
        content: String::new(),
        language: language.clone(),
        activity_key: None,
        activity: String::new(),
        restrict: false,
        rectification: None,
    };
    let id = insert_request(pool, &parsed, Some(&user.id.to_string())).await?;
    audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.request-created",
        json!({
            "requestId": id.to_string(),
            "personId": person_id,
            "kind": "access",
            "channel": "my-area",
        }),
    )
    .await?;
    if instant {
        // Nest `AccessReportService.store(…, selfService=today)`: Mein Bereich sees channel=self-service.
        let today = berlin_today();
        let doc_id = Uuid::now_v7();
        let expires_at = Utc::now() + Duration::days(ACCESS_REPORT_DAYS);
        let created_by = user.id.to_string();
        let mut tx = pool.begin().await?;
        sqlx::query(
            r#"insert into privacy.document (
                 id, kind, person_id, language, include_json, status, created_at, created_by,
                 expires_at, request_id, channel, handed_over_on, handed_over_by
               )
               values ($1, 'access-report', $2, $3, false, 'pending', now(), $4, $5, $6,
                       'self-service', $7, $4)"#,
        )
        .bind(doc_id)
        .bind(&person_id)
        .bind(&language)
        .bind(&created_by)
        .bind(expires_at)
        .bind(id.to_string())
        .bind(&today)
        .execute(&mut *tx)
        .await?;
        let before = history::load_fields(&mut tx, ENTITY, id, &[], &[])
            .await?
            .unwrap_or_default();
        sqlx::query("update privacy.request set access_report_document_id = $2 where id = $1")
            .bind(id)
            .bind(doc_id.to_string())
            .execute(&mut *tx)
            .await?;
        if history::record_updated(&mut tx, &HistoryActor::from(&user), ENTITY, id, None, &before, &[]).await? {
            history::bump_version(&mut tx, ENTITY, id).await?;
        }
        tx.commit().await?;
        audit(
            pool,
            Some(&user.id.to_string()),
            user.impersonator_id().as_deref(),
            "privacy.access-report-created",
            json!({
                "personId": person_id,
                "documentId": doc_id.to_string(),
                "language": language,
                "includeJson": false,
                "requestId": id.to_string(),
                "selfService": true,
            }),
        )
        .await?;
        let key = server_key(auth.config.secret_key.as_deref()).ok_or_else(|| {
            ForgaError::new(StatusCode::SERVICE_UNAVAILABLE, "privacy.noSecretKey")
        })?;
        let pool = pool.clone();
        let close_user = user.clone();
        let request_id = id.to_string();
        tokio::spawn(async move {
            let ready = crate::access_report::generate(&pool, doc_id, key).await;
            if ready {
                // Nest `closeDone` after generate: history + `privacy.request-closed` (not a bare UPDATE).
                let _ = close_request_done(&pool, &close_user, &request_id, &berlin_today()).await;
            }
        });
    }
    me(State(auth), jar, headers).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MyRectificationBody {
    area: Option<String>,
    wrong: Option<String>,
    correct: Option<String>,
}

async fn me_rectification(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    own_session_only(&user)?;
    let person_id = user
        .person_id
        .clone()
        .ok_or_else(|| bad("privacy.noPerson"))?;
    let input: MyRectificationBody = parse_body(body)?;
    let area = input.area.ok_or_else(|| invalid("area", "Invalid input: expected string"))?;
    let area_ok = area
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase())
        && area.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && area.chars().count() <= 60;
    if !area_ok {
        return Err(invalid("area", "Invalid string: must match pattern"));
    }
    let wrong = text("wrong", &input.wrong.unwrap_or_default(), 2000)?;
    let correct = text("correct", &input.correct.unwrap_or_default(), 2000)?;
    if wrong.is_empty() || correct.is_empty() {
        return Err(invalid("wrong", "Too small"));
    }
    let label = area_label(&area);
    let content = format!(
        "{}\nFalsch: {wrong}\nRichtig: {correct}",
        label["de"].as_str().unwrap_or("")
    );
    let content = content.chars().take(5000).collect::<String>();
    let rectification = json!({
        "area": area,
        "wrong": wrong,
        "correct": correct,
        "correctedAt": null,
        "correctedBy": null,
    });
    let parsed = ParsedCreate {
        person_id: Some(person_id.clone()),
        third_party: None,
        kind: "rectification".into(),
        received_on: berlin_today(),
        channel: "my-area".into(),
        identity_checked: true,
        identity_note: String::new(),
        content,
        language: user.language.clone(),
        activity_key: None,
        activity: String::new(),
        restrict: false,
        rectification: Some(rectification),
    };
    let id = insert_request(&auth.db.pool, &parsed, Some(&user.id.to_string())).await?;
    audit(
        &auth.db.pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.request-created",
        json!({
            "requestId": id.to_string(),
            "personId": person_id,
            "kind": "rectification",
            "channel": "my-area",
        }),
    )
    .await?;
    Ok(Json(json!({ "id": id.to_string() })))
}

async fn may_correct(auth: &AuthState, user: &forga_core::auth::AuthedUser, person_id: Option<&str>) -> ApiResult<bool> {
    if grant(user, PRIVACY_MANAGE).is_some() {
        return Ok(true);
    }
    let Some(pid) = person_id else {
        return Ok(false);
    };
    match grant(user, RECTIFICATION_PERMISSION) {
        Some(Grant::Brigade) => Ok(true),
        Some(Grant::Departments(ids)) => {
            let depts = person_departments(&auth.db.pool, pid).await?;
            Ok(depts.iter().any(|d| ids.contains(d)))
        }
        None => Ok(false),
    }
}

async fn rectification_view_dto(auth: &AuthState, id: &str, user: &forga_core::auth::AuthedUser) -> ApiResult<Value> {
    let row = load(&auth.db.pool, id).await?;
    let rect: Option<Value> = row.get("rectification");
    let Some(rect) = rect else {
        return Err(not_found("privacy.requestUnknown"));
    };
    let person_id: Option<String> = row.get("person_id");
    if !may_correct(auth, user, person_id.as_deref()).await? {
        return Err(not_found("privacy.requestUnknown"));
    }
    let mut user_ids = Vec::new();
    if let Some(by) = rect.get("correctedBy").and_then(Value::as_str) {
        user_ids.push(by.to_string());
    }
    let users = display_names(&auth.db.pool, &user_ids).await?;
    let person_name = if let Some(pid) = &person_id {
        person_names(&auth.db.pool, std::slice::from_ref(pid))
            .await?
            .get(pid)
            .cloned()
    } else {
        None
    };
    let extended: Option<String> = row.get("extended_until");
    let due: String = row.get("due_on");
    Ok(json!({
        "id": row.get::<Uuid, _>("id").to_string(),
        "personId": person_id.unwrap_or_default(),
        "personName": person_name,
        "receivedOn": row.get::<String, _>("received_on"),
        "deadline": extended.unwrap_or(due),
        "status": row.get::<String, _>("status"),
        "rectification": rectification_dto(&rect, &users),
    }))
}

async fn rectification_view(
    State(auth): State<AuthState>,
    jar: CookieJar, headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    Ok(Json(rectification_view_dto(&auth, &id, &user).await?))
}

async fn rectification_corrected(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    let pool = &auth.db.pool;
    let existing = load(pool, &id).await?;
    let rect: Option<Value> = existing.get("rectification");
    let Some(mut rect) = rect else {
        return Err(not_found("privacy.requestUnknown"));
    };
    let person_id: Option<String> = existing.get("person_id");
    if !may_correct(&auth, &user, person_id.as_deref()).await? {
        return Err(not_found("privacy.requestUnknown"));
    }
    if rect.get("correctedAt").map(|c| !c.is_null()).unwrap_or(false) {
        return Err(conflict("privacy.alreadyCorrected"));
    }
    rect["correctedAt"] = json!(iso(Utc::now()));
    rect["correctedBy"] = json!(user.id.to_string());
    let row_id: Uuid = existing.get("id");
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, ENTITY, row_id, &[], &[])
        .await?
        .unwrap_or_default();
    sqlx::query("update privacy.request set rectification = $2 where id = $1")
        .bind(row_id)
        .bind(&rect)
        .execute(&mut *tx)
        .await?;
    if history::record_updated(&mut tx, &actor, ENTITY, row_id, None, &before, &[]).await? {
        history::bump_version(&mut tx, ENTITY, row_id).await?;
    }
    tx.commit().await?;
    audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.rectification-corrected",
        json!({
            "requestId": id,
            "personId": person_id,
            "area": rect.get("area"),
        }),
    )
    .await?;
    Ok(Json(rectification_view_dto(&auth, &id, &user).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_months_clamps_end_of_month() {
        assert_eq!(add_months("2026-01-31", 1).as_deref(), Some("2026-02-28"));
        assert_eq!(add_months("2024-01-31", 1).as_deref(), Some("2024-02-29"));
        assert_eq!(add_months("2026-11-15", 1).as_deref(), Some("2026-12-15"));
    }
}

/// Nest `activityName`: the localized name of the register entry, or `null`.
fn activity_name_json(key: Option<&str>) -> Value {
    match (activity_name_for(key, "de"), activity_name_for(key, "en")) {
        (Some(de), Some(en)) => json!({ "de": de, "en": en }),
        _ => Value::Null,
    }
}
