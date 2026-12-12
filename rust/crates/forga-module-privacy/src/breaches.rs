//! Data breaches (Nest `PrivacyBreachesController` / `PrivacyBreaches`): list, get, create, update, affected persons,
//! close, reopen and contact Excel export. Historized (`privacy.breach`); audit and mail notification on create like Nest.
//!
//! Digest deadlines for open authority (Art. 33) and high-risk subject (Art. 34) tasks are registered with the
//! privacy provider in `lib::register_digest`.
//!
//! Breach helpers live in `breach_tools`. Validating `activityKeys` uses the expanded register activities.

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Duration, Utc};
use forga_core::access::assert_version;
use forga_core::auth::AuthState;
use forga_core::digest::{DeadlineInput, Language, Text};
use forga_core::documents::{self, StyledSheet};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_permission, require_user};
use forga_core::history::{self, HistoryActor};
use forga_core::notifications::{self, Notification};
use forga_core::validate::{check_date, invalid, parse_body};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::write::{audit, authorize, bad, iso, is_uuid, not_found, PRIVACY_MANAGE};

const ENTITY: &str = "privacy.breach";
const BREACH_NOTIFICATION_HOURS: i64 = 72;
const RISKS: [&str; 3] = ["unlikely", "risk", "high"];
const VIAS: [&str; 5] = ["letter", "email", "in-person", "posting", "other"];

const COLUMNS: &str = r#"id, title, discovered_at, occurred_from, occurred_until, description, activity_keys,
    data_categories, health, affected_count, affected_person_ids, affected_source, consequences, measures, risk,
    authority_notified_on, authority_reference, authority_not_required, authority_note, subjects_notified_on,
    subjects_notified_via, subjects_note, status, closed_on, created_at, created_by, version"#;

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/privacy/breaches", get(list).post(create))
        .route("/api/privacy/breaches/{id}", get(get_one).put(update))
        .route("/api/privacy/breaches/{id}/affected", put(affected))
        .route("/api/privacy/breaches/{id}/close", post(close))
        .route("/api/privacy/breaches/{id}/reopen", post(reopen))
        .route("/api/privacy/breaches/{id}/contacts.xlsx", get(contacts_xlsx))
        .with_state(auth)
}

/// Nest `PrivacyBreaches.deadlines`: open breaches needing authority notification (72h) or Art. 34 subject notice.
pub(crate) async fn deadlines(db: forga_core::db::Db) -> anyhow::Result<Vec<DeadlineInput>> {
    let rows = sqlx::query(
        r#"select id, discovered_at, authority_notified_on, authority_not_required, risk, subjects_notified_on
           from privacy.breach where status = 'open'"#,
    )
    .fetch_all(&db.pool)
    .await?;
    let mut out = Vec::new();
    for r in &rows {
        let id: Uuid = r.get("id");
        let discovered: DateTime<Utc> = r.get("discovered_at");
        let by = notify_by(discovered);
        let due_on = berlin_date_of(by);
        let label = berlin_date_time(discovered, Language::De);
        let base = |deadline_id: String, kind: &str, title: Text| DeadlineInput {
            id: deadline_id,
            kind: kind.into(),
            title,
            subject_type: "privacy.breach".into(),
            subject_id: id.to_string(),
            subject_label: label.clone(),
            due_on: due_on.clone(),
            lead_days: 366,
            department_ids: vec![],
            permissions: vec![PRIVACY_MANAGE.into()],
            person_ids: None,
            group: None,
            health: false,
            person_id: None,
            to: Some(format!("/privacy/breaches/{id}")),
            held: true,
        };
        let authority_on: Option<String> = r.get("authority_notified_on");
        let not_required: bool = r.get("authority_not_required");
        if authority_on.is_none() && !not_required {
            let by_de = berlin_date_time(by, Language::De);
            let by_en = berlin_date_time(by, Language::En);
            out.push(base(
                format!("privacy-breach:{id}"),
                "privacy-breach",
                Text::new(
                    format!("Datenpanne der Aufsichtsbehörde melden (bis {by_de})"),
                    format!("Notify the data breach to the supervisory authority (by {by_en})"),
                ),
            ));
        }
        let risk: Option<String> = r.get("risk");
        let subjects_on: Option<String> = r.get("subjects_notified_on");
        if risk.as_deref() == Some("high") && subjects_on.is_none() {
            out.push(base(
                format!("privacy-breach-subjects:{id}"),
                "privacy-breach-subjects",
                Text::new(
                    "Betroffene Personen über die Datenpanne benachrichtigen (Art. 34)",
                    "Notify the persons affected by the data breach (Art. 34)",
                ),
            ));
        }
    }
    Ok(out)
}

fn notify_by(discovered_at: DateTime<Utc>) -> DateTime<Utc> {
    discovered_at + Duration::hours(BREACH_NOTIFICATION_HOURS)
}

fn berlin_date_of(at: DateTime<Utc>) -> String {
    use chrono_tz::Europe::Berlin;
    at.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

fn berlin_date_time(at: DateTime<Utc>, language: Language) -> String {
    use chrono_tz::Europe::Berlin;
    let local = at.with_timezone(&Berlin);
    match language {
        Language::De => local.format("%d.%m.%Y %H:%M").to_string(),
        Language::En => local.format("%Y-%m-%d %H:%M").to_string(),
    }
}

#[derive(Deserialize)]
struct ListQuery {
    state: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BreachBody {
    title: Option<String>,
    discovered_at: Option<String>,
    occurred_from: Option<String>,
    occurred_until: Option<String>,
    description: Option<String>,
    activity_keys: Option<Vec<String>>,
    data_categories: Option<String>,
    health: Option<bool>,
    affected_count: Option<i32>,
    consequences: Option<String>,
    measures: Option<String>,
    risk: Option<String>,
    authority_notified_on: Option<String>,
    authority_reference: Option<String>,
    authority_not_required: Option<bool>,
    authority_note: Option<String>,
    subjects_notified_on: Option<String>,
    subjects_notified_via: Option<String>,
    subjects_note: Option<String>,
    version: Option<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AffectedBody {
    version: Option<i32>,
    person_ids: Option<Vec<String>>,
    source: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CloseBody {
    version: Option<i32>,
    closed_on: Option<String>,
}

#[derive(Deserialize)]
struct VersionBody {
    version: Option<i32>,
}

struct ParsedBreach {
    title: String,
    discovered_at: DateTime<Utc>,
    occurred_from: Option<String>,
    occurred_until: Option<String>,
    description: String,
    activity_keys: Value,
    data_categories: String,
    health: bool,
    affected_count: Option<i32>,
    consequences: String,
    measures: String,
    risk: Option<String>,
    authority_notified_on: Option<String>,
    authority_reference: String,
    authority_not_required: bool,
    authority_note: String,
    subjects_notified_on: Option<String>,
    subjects_notified_via: Option<String>,
    subjects_note: String,
}

fn trim_default(value: Option<String>, max: usize) -> ApiResult<String> {
    let text = value.unwrap_or_default();
    let trimmed = text.trim();
    if trimmed.chars().count() > max {
        return Err(invalid("value", &format!("Too big: expected string to have <={max} characters")));
    }
    Ok(trimmed.to_string())
}

/// Nest `assertValid`: every activity of the breach is in the register options.
async fn check_activities(pool: &PgPool, input: &ParsedBreach) -> ApiResult<()> {
    for key in input.activity_keys.as_array().into_iter().flatten().filter_map(|k| k.as_str()) {
        if !crate::register::is_active_key(pool, key).await? {
            return Err(bad("privacy.activityUnknown"));
        }
    }
    Ok(())
}

fn parse_breach(body: BreachBody, require_title: bool) -> ApiResult<ParsedBreach> {
    let title = body.title.unwrap_or_default();
    let title = title.trim().to_string();
    if require_title && title.chars().count() < 3 {
        return Err(invalid("title", "Too small: expected string to have >=3 characters"));
    }
    if title.chars().count() > 200 {
        return Err(invalid("title", "Too big: expected string to have <=200 characters"));
    }
    let discovered_raw = body
        .discovered_at
        .ok_or_else(|| invalid("discoveredAt", "Invalid input: expected string"))?;
    let discovered_at = DateTime::parse_from_rfc3339(&discovered_raw)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| invalid("discoveredAt", "Invalid datetime"))?;
    if discovered_at > Utc::now() + Duration::seconds(60) {
        return Err(bad("privacy.discoveredInFuture"));
    }
    let occurred_from = match body.occurred_from.filter(|s| !s.is_empty()) {
        Some(d) => {
            check_date("occurredFrom", &d)?;
            Some(d)
        }
        None => None,
    };
    let occurred_until = match body.occurred_until.filter(|s| !s.is_empty()) {
        Some(d) => {
            check_date("occurredUntil", &d)?;
            Some(d)
        }
        None => None,
    };
    if let (Some(from), Some(until)) = (&occurred_from, &occurred_until) {
        if until < from {
            return Err(bad("privacy.periodInvalid"));
        }
    }
    let discovered_on = berlin_date_of(discovered_at);
    let authority_notified_on = match body.authority_notified_on.filter(|s| !s.is_empty()) {
        Some(d) => {
            check_date("authorityNotifiedOn", &d)?;
            Some(d)
        }
        None => None,
    };
    let subjects_notified_on = match body.subjects_notified_on.filter(|s| !s.is_empty()) {
        Some(d) => {
            check_date("subjectsNotifiedOn", &d)?;
            Some(d)
        }
        None => None,
    };
    if authority_notified_on.as_ref().is_some_and(|d| d < &discovered_on) {
        return Err(bad("privacy.notifiedBeforeDiscovered"));
    }
    if subjects_notified_on.as_ref().is_some_and(|d| d < &discovered_on) {
        return Err(bad("privacy.notifiedBeforeDiscovered"));
    }
    let authority_not_required = body.authority_not_required.unwrap_or(false);
    if authority_notified_on.is_some() && authority_not_required {
        return Err(bad("privacy.authorityNotifiedAndNotRequired"));
    }
    let subjects_notified_via = body.subjects_notified_via.filter(|s| !s.is_empty());
    if subjects_notified_on.is_some() && subjects_notified_via.is_none() {
        return Err(bad("privacy.notificationWayMissing"));
    }
    if let Some(via) = &subjects_notified_via {
        if !VIAS.contains(&via.as_str()) {
            return Err(invalid("subjectsNotifiedVia", "Invalid option"));
        }
    }
    let risk = body.risk.filter(|s| !s.is_empty());
    if let Some(risk) = &risk {
        if !RISKS.contains(&risk.as_str()) {
            return Err(invalid("risk", "Invalid option"));
        }
    }
    let activity_keys = body.activity_keys.unwrap_or_default();
    if activity_keys.len() > 50 {
        return Err(invalid("activityKeys", "Too big: expected array to have <=50 items"));
    }
    for key in &activity_keys {
        if key.chars().count() > 100 {
            return Err(invalid("activityKeys", "Too big: expected string to have <=100 characters"));
        }
    }
    let mut unique = Vec::new();
    for key in activity_keys {
        if !unique.contains(&key) {
            unique.push(key);
        }
    }
    let affected_count = body.affected_count;
    if let Some(count) = affected_count {
        if !(0..=1_000_000).contains(&count) {
            return Err(invalid("affectedCount", "Number out of range"));
        }
    }
    Ok(ParsedBreach {
        title,
        discovered_at,
        occurred_from,
        occurred_until,
        description: trim_default(body.description, 10_000)?,
        activity_keys: json!(unique),
        data_categories: trim_default(body.data_categories, 2_000)?,
        health: body.health.unwrap_or(false),
        affected_count,
        consequences: trim_default(body.consequences, 5_000)?,
        measures: trim_default(body.measures, 5_000)?,
        risk,
        authority_notified_on,
        authority_reference: trim_default(body.authority_reference, 200)?,
        authority_not_required,
        authority_note: trim_default(body.authority_note, 2_000)?,
        subjects_notified_via: if subjects_notified_on.is_some() {
            subjects_notified_via
        } else {
            None
        },
        subjects_notified_on,
        subjects_note: trim_default(body.subjects_note, 2_000)?,
    })
}

async fn load(pool: &PgPool, id: &str) -> ApiResult<sqlx::postgres::PgRow> {
    if !is_uuid(id) {
        return Err(not_found("privacy.breachUnknown"));
    }
    sqlx::query(sqlx::AssertSqlSafe(format!("select {COLUMNS} from privacy.breach where id = $1")))
        .bind(Uuid::parse_str(id).unwrap())
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| not_found("privacy.breachUnknown"))
}

async fn affected_persons(pool: &PgPool, ids: &[String]) -> ApiResult<Vec<Value>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        r#"select id::text as id, first_name, last_name from masterdata.person
           where id::text = any($1)
           order by lower(last_name), lower(first_name)"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<String, _>("id"),
                "firstName": r.get::<String, _>("first_name"),
                "lastName": r.get::<String, _>("last_name"),
            })
        })
        .collect())
}

async fn to_dto(pool: &PgPool, row: &sqlx::postgres::PgRow) -> ApiResult<Value> {
    let discovered: DateTime<Utc> = row.get("discovered_at");
    let created: DateTime<Utc> = row.get("created_at");
    let person_ids: Value = row.get("affected_person_ids");
    let ids: Vec<String> = person_ids
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let persons = affected_persons(pool, &ids).await?;
    let created_by: Option<String> = row.get("created_by");
    let created_by_name: Option<String> = match &created_by {
        Some(id) => {
            sqlx::query_scalar(r#"select display_name from core."user" where id::text = $1"#)
                .bind(id)
                .fetch_optional(pool)
                .await?
        }
        None => None,
    };
    Ok(json!({
        "id": row.get::<Uuid, _>("id").to_string(),
        "title": row.get::<String, _>("title"),
        "discoveredAt": iso(discovered),
        "notifyBy": iso(notify_by(discovered)),
        "occurredFrom": row.get::<Option<String>, _>("occurred_from"),
        "occurredUntil": row.get::<Option<String>, _>("occurred_until"),
        "description": row.get::<String, _>("description"),
        "activityKeys": row.get::<Value, _>("activity_keys"),
        "dataCategories": row.get::<String, _>("data_categories"),
        "health": row.get::<bool, _>("health"),
        "affectedCount": row.get::<Option<i32>, _>("affected_count"),
        "affectedPersonIds": person_ids,
        "affectedPersons": persons,
        "affectedSource": row.get::<String, _>("affected_source"),
        "consequences": row.get::<String, _>("consequences"),
        "measures": row.get::<String, _>("measures"),
        "risk": row.get::<Option<String>, _>("risk"),
        "authorityNotifiedOn": row.get::<Option<String>, _>("authority_notified_on"),
        "authorityReference": row.get::<String, _>("authority_reference"),
        "authorityNotRequired": row.get::<bool, _>("authority_not_required"),
        "authorityNote": row.get::<String, _>("authority_note"),
        "subjectsNotifiedOn": row.get::<Option<String>, _>("subjects_notified_on"),
        "subjectsNotifiedVia": row.get::<Option<String>, _>("subjects_notified_via"),
        "subjectsNote": row.get::<String, _>("subjects_note"),
        "status": row.get::<String, _>("status"),
        "closedOn": row.get::<Option<String>, _>("closed_on"),
        "createdAt": iso(created),
        "createdByName": created_by_name,
        "version": row.get::<i32, _>("version"),
    }))
}

async fn list(
    State(auth): State<AuthState>,
    jar: CookieJar, headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    forga_core::guard::require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let state = q.state.as_deref();
    let rows = match state {
        Some("open") | Some("closed") => {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "select {COLUMNS} from privacy.breach where status = $1 order by discovered_at desc"
            )))
            .bind(state.unwrap())
            .fetch_all(&auth.db.pool)
            .await?
        }
        _ => {
            sqlx::query(sqlx::AssertSqlSafe(format!("select {COLUMNS} from privacy.breach order by discovered_at desc")))
                .fetch_all(&auth.db.pool)
                .await?
        }
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        items.push(to_dto(&auth.db.pool, row).await?);
    }
    Ok(Json(json!(items)))
}

async fn get_one(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    forga_core::guard::require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let row = load(&auth.db.pool, &id).await?;
    Ok(Json(to_dto(&auth.db.pool, &row).await?))
}

async fn create(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let input = parse_breach(parse_body(body)?, true)?;
    check_activities(&auth.db.pool, &input).await?;
    let id = Uuid::now_v7();
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    sqlx::query(
        r#"insert into privacy.breach (
             id, title, discovered_at, occurred_from, occurred_until, description, activity_keys, data_categories,
             health, affected_count, consequences, measures, risk, authority_notified_on, authority_reference,
             authority_not_required, authority_note, subjects_notified_on, subjects_notified_via, subjects_note,
             status, created_at, created_by, version
           ) values (
             $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20,
             'open', now(), $21, 1
           )"#,
    )
    .bind(id)
    .bind(&input.title)
    .bind(input.discovered_at)
    .bind(input.occurred_from.as_deref())
    .bind(input.occurred_until.as_deref())
    .bind(&input.description)
    .bind(&input.activity_keys)
    .bind(&input.data_categories)
    .bind(input.health)
    .bind(input.affected_count)
    .bind(&input.consequences)
    .bind(&input.measures)
    .bind(input.risk.as_deref())
    .bind(input.authority_notified_on.as_deref())
    .bind(&input.authority_reference)
    .bind(input.authority_not_required)
    .bind(&input.authority_note)
    .bind(input.subjects_notified_on.as_deref())
    .bind(input.subjects_notified_via.as_deref())
    .bind(&input.subjects_note)
    .bind(user.id.to_string())
    .execute(&mut *tx)
    .await?;
    history::record_created(&mut tx, &actor, ENTITY, id, None, &[]).await?;
    tx.commit().await?;
    audit(
        &auth.db.pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.breach-recorded",
        json!({ "breachId": id.to_string() }),
    )
    .await?;
    let by = notify_by(input.discovered_at);
    let by_de = berlin_date_time(by, Language::De);
    let by_en = berlin_date_time(by, Language::En);
    let compose = move |language: Language, display_name: &str| match language {
        Language::De => (
            "f.orga: Datenpanne erfasst".into(),
            format!(
                "Guten Tag {display_name},\n\nin f.orga wurde eine Datenpanne erfasst. Ist sie meldepflichtig, muss die Aufsichtsbehörde bis {by_de} informiert werden (Art. 33 DSGVO). Einzelheiten nur in f.orga."
            ),
        ),
        Language::En => (
            "f.orga: data breach recorded".into(),
            format!(
                "Hello {display_name},\n\na data breach was recorded in f.orga. If it is to be notified, the supervisory authority must be informed by {by_en} (Art. 33 GDPR). Details only in f.orga."
            ),
        ),
    };
    let _ = notifications::notify(
        &auth,
        &Notification {
            permission: PRIVACY_MANAGE,
            department_id: None,
            action: "privacy.breach-mailed",
            details: json!({ "breachId": id.to_string() }),
            path: Some(&format!("/privacy/breaches/{id}")),
            compose: &compose,
        },
    )
    .await;
    let row = load(&auth.db.pool, &id.to_string()).await?;
    Ok(Json(to_dto(&auth.db.pool, &row).await?))
}

async fn update(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let body: BreachBody = parse_body(body)?;
    let version = body.version;
    let input = parse_breach(body, true)?;
    let pool = &auth.db.pool;
    check_activities(pool, &input).await?;
    let existing = load(pool, &id).await?;
    let row_id: Uuid = existing.get("id");
    assert_version(existing.get("version"), version)?;
    if existing.get::<String, _>("status") == "closed" {
        return Err(ForgaError::conflict("privacy.breachClosed"));
    }
    let before_authority: Option<String> = existing.get("authority_notified_on");
    let before_not_required: bool = existing.get("authority_not_required");
    let before_subjects: Option<String> = existing.get("subjects_notified_on");
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, ENTITY, row_id, &[], &[])
        .await?
        .unwrap_or_default();
    sqlx::query(
        r#"update privacy.breach set
             title = $2, discovered_at = $3, occurred_from = $4, occurred_until = $5, description = $6,
             activity_keys = $7, data_categories = $8, health = $9, affected_count = $10, consequences = $11,
             measures = $12, risk = $13, authority_notified_on = $14, authority_reference = $15,
             authority_not_required = $16, authority_note = $17, subjects_notified_on = $18,
             subjects_notified_via = $19, subjects_note = $20
           where id = $1"#,
    )
    .bind(row_id)
    .bind(&input.title)
    .bind(input.discovered_at)
    .bind(input.occurred_from.as_deref())
    .bind(input.occurred_until.as_deref())
    .bind(&input.description)
    .bind(&input.activity_keys)
    .bind(&input.data_categories)
    .bind(input.health)
    .bind(input.affected_count)
    .bind(&input.consequences)
    .bind(&input.measures)
    .bind(input.risk.as_deref())
    .bind(input.authority_notified_on.as_deref())
    .bind(&input.authority_reference)
    .bind(input.authority_not_required)
    .bind(&input.authority_note)
    .bind(input.subjects_notified_on.as_deref())
    .bind(input.subjects_notified_via.as_deref())
    .bind(&input.subjects_note)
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
        "privacy.breach-changed",
        json!({ "breachId": id }),
    )
    .await?;
    if input.authority_notified_on.is_some() && input.authority_notified_on != before_authority {
        audit(
            pool,
            Some(&user.id.to_string()),
            user.impersonator_id().as_deref(),
            "privacy.breach-authority-notified",
            json!({
                "breachId": id,
                "notifiedOn": input.authority_notified_on,
                "reference": input.authority_reference,
            }),
        )
        .await?;
    }
    if input.authority_not_required && !before_not_required {
        audit(
            pool,
            Some(&user.id.to_string()),
            user.impersonator_id().as_deref(),
            "privacy.breach-not-notifiable",
            json!({ "breachId": id, "reason": input.authority_note }),
        )
        .await?;
    }
    if input.subjects_notified_on.is_some() && input.subjects_notified_on != before_subjects {
        audit(
            pool,
            Some(&user.id.to_string()),
            user.impersonator_id().as_deref(),
            "privacy.breach-subjects-notified",
            json!({
                "breachId": id,
                "notifiedOn": input.subjects_notified_on,
                "via": input.subjects_notified_via,
            }),
        )
        .await?;
    }
    let row = load(pool, &id).await?;
    Ok(Json(to_dto(pool, &row).await?))
}

async fn affected(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let input: AffectedBody = parse_body(body)?;
    let person_ids = input.person_ids.unwrap_or_default();
    if person_ids.len() > 10_000 {
        return Err(invalid("personIds", "Too big: expected array to have <=10000 items"));
    }
    if person_ids.iter().any(|p| !is_uuid(p)) {
        return Err(invalid("personIds", "Invalid UUID"));
    }
    let mut unique = Vec::new();
    for p in person_ids {
        if !unique.contains(&p) {
            unique.push(p);
        }
    }
    let source = trim_default(input.source, 500)?;
    let pool = &auth.db.pool;
    let existing = load(pool, &id).await?;
    let row_id: Uuid = existing.get("id");
    assert_version(existing.get("version"), input.version)?;
    if existing.get::<String, _>("status") == "closed" {
        return Err(ForgaError::conflict("privacy.breachClosed"));
    }
    if !unique.is_empty() {
        let known: Vec<String> = sqlx::query_scalar("select id::text from masterdata.person where id::text = any($1)")
            .bind(&unique)
            .fetch_all(pool)
            .await?;
        if known.len() != unique.len() {
            return Err(bad("privacy.personUnknown"));
        }
    }
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, ENTITY, row_id, &[], &[])
        .await?
        .unwrap_or_default();
    sqlx::query("update privacy.breach set affected_person_ids = $2, affected_source = $3 where id = $1")
        .bind(row_id)
        .bind(json!(unique))
        .bind(&source)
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
        "privacy.breach-affected-recorded",
        json!({ "breachId": id, "count": unique.len(), "source": source }),
    )
    .await?;
    let row = load(pool, &id).await?;
    Ok(Json(to_dto(pool, &row).await?))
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
    let closed_on = input
        .closed_on
        .ok_or_else(|| invalid("closedOn", "Invalid input: expected string"))?;
    check_date("closedOn", &closed_on)?;
    let pool = &auth.db.pool;
    let existing = load(pool, &id).await?;
    let row_id: Uuid = existing.get("id");
    assert_version(existing.get("version"), input.version)?;
    if existing.get::<String, _>("status") == "closed" {
        return Err(ForgaError::conflict("privacy.breachClosed"));
    }
    let authority_on: Option<String> = existing.get("authority_notified_on");
    let not_required: bool = existing.get("authority_not_required");
    if authority_on.is_none() && !not_required {
        return Err(bad("privacy.breachAuthorityOpen"));
    }
    let discovered: DateTime<Utc> = existing.get("discovered_at");
    if closed_on < berlin_date_of(discovered) {
        return Err(bad("privacy.closedBeforeDiscovered"));
    }
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, ENTITY, row_id, &[], &[])
        .await?
        .unwrap_or_default();
    sqlx::query("update privacy.breach set status = 'closed', closed_on = $2 where id = $1")
        .bind(row_id)
        .bind(&closed_on)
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
        "privacy.breach-closed",
        json!({ "breachId": id }),
    )
    .await?;
    let row = load(pool, &id).await?;
    Ok(Json(to_dto(pool, &row).await?))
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
    if existing.get::<String, _>("status") != "closed" {
        return Err(ForgaError::conflict("privacy.breachOpen"));
    }
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, ENTITY, row_id, &[], &[])
        .await?
        .unwrap_or_default();
    sqlx::query("update privacy.breach set status = 'open', closed_on = null where id = $1")
        .bind(row_id)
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
        "privacy.breach-reopened",
        json!({ "breachId": id }),
    )
    .await?;
    let row = load(pool, &id).await?;
    Ok(Json(to_dto(pool, &row).await?))
}

#[derive(Deserialize)]
struct ContactsQuery {
    language: Option<String>,
}

fn format_day_contacts(date: &str, language: &str) -> String {
    if date.is_empty() {
        return String::new();
    }
    let day = &date[..date.len().min(10)];
    let parts: Vec<&str> = day.split('-').collect();
    if parts.len() == 3 && language == "de" {
        format!("{}.{}.{}", parts[2], parts[1], parts[0])
    } else {
        day.to_string()
    }
}

/// Contact list of the affected persons for the Art. 34 notification (Nest `GET …/contacts.xlsx`).
async fn contacts_xlsx(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<ContactsQuery>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let row = load(&auth.db.pool, &id).await?;
    let lang = if q.language.as_deref() == Some("en") {
        "en"
    } else {
        "de"
    };
    let discovered: DateTime<Utc> = row.get("discovered_at");
    let subjects_notified_on: Option<String> = row.get("subjects_notified_on");
    let person_ids: Value = row.get("affected_person_ids");
    let ids: Vec<String> = person_ids
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let persons = if ids.is_empty() {
        Vec::new()
    } else {
        sqlx::query(
            r#"select last_name, first_name, street, postal_code, city, email,
                      coalesce(nullif(phone_mobile, ''), nullif(phone_private, ''), '') as phone
               from masterdata.person
               where id::text = any($1)
               order by lower(last_name), lower(first_name)"#,
        )
        .bind(&ids)
        .fetch_all(&auth.db.pool)
        .await?
    };
    let title = if lang == "de" {
        "Benachrichtigung nach Art. 34 DSGVO"
    } else {
        "Notification under Art. 34 GDPR"
    };
    let when = berlin_date_time(
        discovered,
        if lang == "en" {
            Language::En
        } else {
            Language::De
        },
    );
    let subtitle = if lang == "de" {
        format!(
            "Datenpanne vom {when} · {} Personen · Personenbezogene Daten – nur für die Benachrichtigung, danach löschen",
            persons.len()
        )
    } else {
        format!(
            "Data breach of {when} · {} persons · Personal data – only for the notification, delete afterwards",
            persons.len()
        )
    };
    let notified = subjects_notified_on
        .as_deref()
        .map(|d| format_day_contacts(d, lang))
        .unwrap_or_default();
    let rows: Vec<Vec<String>> = persons
        .iter()
        .map(|p| {
            vec![
                p.get::<String, _>("last_name"),
                p.get::<String, _>("first_name"),
                p.get::<String, _>("street"),
                p.get::<String, _>("postal_code"),
                p.get::<String, _>("city"),
                p.get::<String, _>("email"),
                p.get::<String, _>("phone"),
                notified.clone(),
            ]
        })
        .collect();
    let headers: Vec<String> = if lang == "de" {
        ["Nachname", "Vorname", "Straße", "PLZ", "Ort", "E-Mail", "Telefon", "Benachrichtigt am"]
            .into_iter()
            .map(str::to_string)
            .collect()
    } else {
        ["Last name", "First name", "Street", "Postal code", "City", "E-mail", "Phone", "Notified on"]
            .into_iter()
            .map(str::to_string)
            .collect()
    };
    let sheet = StyledSheet {
        name: if lang == "de" {
            "Kontakte".into()
        } else {
            "Contacts".into()
        },
        title: title.into(),
        subtitle,
        headers,
        rows,
        widths: vec![18.0, 16.0, 26.0, 8.0, 18.0, 30.0, 18.0, 16.0],
        purpose: None,
        footer: None, numeric: Vec::new() };
    let bytes = documents::render_styled_workbook(&[sheet]).map_err(|_| {
        ForgaError::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "privacy.generationFailed",
        )
    })?;
    audit(
        &auth.db.pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.breach-contacts-exported",
        json!({ "breachId": id, "count": persons.len() }),
    )
    .await?;
    let filename = format!(
        "{}-{}.xlsx",
        if lang == "de" {
            "benachrichtigung"
        } else {
            "notification"
        },
        berlin_date_of(discovered)
    );
    Ok(documents::file_response(
        bytes,
        documents::XLSX_CONTENT_TYPE,
        &filename,
        false,
    ))
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    #[test]
    fn notify_deadline_is_72_hours() {
        let at = Utc.with_ymd_and_hms(2026, 11, 25, 10, 0, 0).unwrap();
        assert_eq!(notify_by(at), Utc.with_ymd_and_hms(2026, 11, 28, 10, 0, 0).unwrap());
    }
}
