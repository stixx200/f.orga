//! Duty-officer HTTP routes (roster + EvD incident card) and import runner.

mod compensation;
mod digest;
mod duty_events;
mod events;
mod evd_reports;
mod export;
pub mod import_roster;
mod person_data;

pub use events::register_events;

/// Registers missing EvD-report deadlines with the weekly digest (Nest `EvdReports`).
pub fn register_digest() {
    digest::register_digest();
}

/// Registers duty-officer `describePerson` / erasure handlers.
pub fn register_person_data() {
    person_data::register_person_data();
}

/// Nest `ExportRegistry.register('duty-officer', …)`.
pub fn register_export() {
    export::register_export();
}

/// Nest duty-officer history permissions.
pub fn register_history() {
    forga_core::history_api::register_permission("duty_officer.duty_assignment", "duty-officer.roster.manage");
    forga_core::history_api::register_permission("duty_officer.incident_exemption", "duty-officer.read");
}

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, NaiveDate, Utc};
use forga_core::auth::AuthState;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor};
use forga_core::validate::berlin_day_start;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use compensation::{duty_compensation, DutyKind};

const ROSTER_PERM: &str = "duty-officer.roster.manage";
const READ_PERM: &str = "duty-officer.read";
const DUTY_ENTITY: &str = "duty_officer.duty_assignment";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route(
            "/api/duty-officer/roster",
            get(roster).post(create_duty),
        )
        .route(
            "/api/duty-officer/roster/{id}",
            put(update_duty).delete(remove_duty),
        )
        .route("/api/duty-officer/roster/republish", post(republish))
        .with_state(auth.clone())
        .merge(evd_reports::routes(auth))
}

async fn load_kinds(auth: &AuthState) -> ApiResult<Vec<DutyKind>> {
    let value: Option<Value> = sqlx::query_scalar(
        r#"select value from core.setting where section = 'duty-officer.general'"#,
    )
    .fetch_optional(&auth.db.pool)
    .await?;
    let Some(value) = value else {
        return Ok(vec![]);
    };
    let kinds = value
        .get("dutyKinds")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(kinds
        .into_iter()
        .filter_map(|k| {
            let key = k.get("key")?.as_str()?.to_string();
            let unit = k
                .get("unit")
                .and_then(|v| v.as_str())
                .unwrap_or("full-day")
                .to_string();
            let rates = k
                .get("rates")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|r| {
                    Some((
                        r.get("validFrom")?.as_str()?.to_string(),
                        r.get("amountPerDay")?.as_f64()?,
                    ))
                })
                .collect();
            Some(DutyKind { key, unit, rates })
        })
        .collect())
}

fn to_dto(r: &sqlx::postgres::PgRow, kinds: &[DutyKind]) -> Value {
    let from: DateTime<Utc> = r.get("from");
    let to: DateTime<Utc> = r.get("to");
    let from_iso = from.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let to_iso = to.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let kind: String = r.get("kind");
    let comp = duty_compensation(&from_iso, &to_iso, &kind, kinds);
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "personId": r.get::<String, _>("person_id"),
        "kind": kind,
        "from": from_iso,
        "to": to_iso,
        "notes": r.get::<String, _>("notes"),
        "externalUid": r.get::<Option<String>, _>("external_uid"),
        "days": comp.days,
        "rate": comp.rate,
        "amount": comp.amount,
        "version": r.get::<i32, _>("version"),
    })
}

#[derive(Debug, Default, Deserialize)]
struct RosterQuery {
    from: Option<String>,
    to: Option<String>,
}

/// Nest `berlinDayAfter`: start of the calendar day after `date` (Europe/Berlin).
fn berlin_day_after(date: &str) -> ApiResult<DateTime<Utc>> {
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .map_err(|_| ForgaError::new(StatusCode::BAD_REQUEST, "validation.failed"))?;
    let next = day
        .succ_opt()
        .ok_or_else(|| ForgaError::new(StatusCode::BAD_REQUEST, "validation.failed"))?;
    berlin_day_start(&next.format("%Y-%m-%d").to_string())
}

/// Nest `RosterController.list`: optional `from`/`to` (Berlin calendar days) overlap filter.
async fn roster(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<RosterQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    if !AuthState::can(&user, READ_PERM) && !AuthState::can(&user, ROSTER_PERM) {
        require_permission(&auth, &user, READ_PERM).await?;
    }
    let kinds = load_kinds(&auth).await?;
    // Nest: `to > berlinDayStart(from)` and `from < berlinDayAfter(to)`.
    let from_bound = match query.from.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(day) => Some(berlin_day_start(day)?),
        None => None,
    };
    let to_bound = match query.to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(day) => Some(berlin_day_after(day)?),
        None => None,
    };
    let rows = sqlx::query(
        r#"select id, person_id, kind, "from", "to", notes, external_uid, version
           from duty_officer.duty_assignment
           where ($1::timestamptz is null or "to" > $1)
             and ($2::timestamptz is null or "from" < $2)
           order by "from" asc"#,
    )
    .bind(from_bound)
    .bind(to_bound)
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(Json(json!(
        rows.iter().map(|r| to_dto(r, &kinds)).collect::<Vec<_>>()
    )))
}

#[derive(Debug, Deserialize)]
struct DutyBody {
    #[serde(rename = "personId")]
    person_id: String,
    kind: String,
    from: String,
    to: String,
    #[serde(default)]
    notes: String,
    version: Option<i32>,
}

/// Nest `refuseRestricted(isRestricted(personId))`: no new duties for Art. 18 restricted persons.
async fn refuse_restricted(auth: &AuthState, person_id: &str) -> ApiResult<()> {
    if forga_core::privacy::is_restricted(&auth.db.pool, person_id).await? {
        return Err(ForgaError::new(
            StatusCode::FORBIDDEN,
            "privacy.processingRestricted",
        ));
    }
    Ok(())
}

async fn validate(
    auth: &AuthState,
    body: &DutyBody,
) -> ApiResult<Vec<DutyKind>> {
    let kinds = load_kinds(auth).await?;
    if !kinds.iter().any(|k| k.key == body.kind) {
        return Err(ForgaError::new(
            StatusCode::BAD_REQUEST,
            "duty-officer.unknownKind",
        ));
    }
    let from = DateTime::parse_from_rfc3339(&body.from)
        .map_err(|_| ForgaError::new(StatusCode::BAD_REQUEST, "validation.failed"))?
        .with_timezone(&Utc);
    let to = DateTime::parse_from_rfc3339(&body.to)
        .map_err(|_| ForgaError::new(StatusCode::BAD_REQUEST, "validation.failed"))?
        .with_timezone(&Utc);
    if to <= from {
        return Err(ForgaError::new(StatusCode::BAD_REQUEST, "validation.failed"));
    }
    let exists: bool = sqlx::query_scalar(
        r#"select exists(select 1 from masterdata.person where id::text = $1)"#,
    )
    .bind(&body.person_id)
    .fetch_one(&auth.db.pool)
    .await?;
    if !exists {
        return Err(ForgaError::new(
            StatusCode::BAD_REQUEST,
            "duty-officer.unknownPerson",
        ));
    }
    refuse_restricted(auth, &body.person_id).await?;
    Ok(kinds)
}

async fn create_duty(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<DutyBody>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ROSTER_PERM).await?;
    let kinds = validate(&auth, &body).await?;
    let from = DateTime::parse_from_rfc3339(&body.from)
        .unwrap()
        .with_timezone(&Utc);
    let to = DateTime::parse_from_rfc3339(&body.to)
        .unwrap()
        .with_timezone(&Utc);
    let id = Uuid::now_v7();
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    sqlx::query(
        r#"insert into duty_officer.duty_assignment
           (id, person_id, kind, "from", "to", notes, external_uid, version)
           values ($1, $2, $3, $4, $5, $6, null, 1)"#,
    )
    .bind(id)
    .bind(&body.person_id)
    .bind(&body.kind)
    .bind(from)
    .bind(to)
    .bind(&body.notes)
    .execute(&mut *tx)
    .await?;
    history::record_created(&mut tx, &actor, DUTY_ENTITY, id, None, &[]).await?;
    tx.commit().await?;
    let row = sqlx::query(
        r#"select id, person_id, kind, "from", "to", notes, external_uid, version
           from duty_officer.duty_assignment where id = $1"#,
    )
    .bind(id)
    .fetch_one(&auth.db.pool)
    .await?;
    duty_events::publish_changed(&auth, std::slice::from_ref(&row)).await;
    Ok(Json(to_dto(&row, &kinds)))
}

async fn update_duty(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<DutyBody>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ROSTER_PERM).await?;
    let kinds = validate(&auth, &body).await?;
    let from = DateTime::parse_from_rfc3339(&body.from)
        .unwrap()
        .with_timezone(&Utc);
    let to = DateTime::parse_from_rfc3339(&body.to)
        .unwrap()
        .with_timezone(&Utc);
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let before = history::load_fields(&mut tx, DUTY_ENTITY, id, &[], &[])
        .await?
        .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "not_found"))?;
    sqlx::query(
        r#"update duty_officer.duty_assignment
           set person_id = $2, kind = $3, "from" = $4, "to" = $5, notes = $6
           where id = $1"#,
    )
    .bind(id)
    .bind(&body.person_id)
    .bind(&body.kind)
    .bind(from)
    .bind(to)
    .bind(&body.notes)
    .execute(&mut *tx)
    .await?;
    if history::record_updated(&mut tx, &actor, DUTY_ENTITY, id, None, &before, &[]).await? {
        history::bump_version(&mut tx, DUTY_ENTITY, id).await?;
    }
    tx.commit().await?;
    let row = sqlx::query(
        r#"select id, person_id, kind, "from", "to", notes, external_uid, version
           from duty_officer.duty_assignment where id = $1"#,
    )
    .bind(id)
    .fetch_one(&auth.db.pool)
    .await?;
    duty_events::publish_changed(&auth, std::slice::from_ref(&row)).await;
    Ok(Json(to_dto(&row, &kinds)))
}

async fn remove_duty(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ROSTER_PERM).await?;
    let row = sqlx::query(
        r#"select id, person_id, kind, "from", "to", notes, external_uid, version
           from duty_officer.duty_assignment where id = $1"#,
    )
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "not_found"))?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    history::record_deleted(&mut tx, &actor, DUTY_ENTITY, id, None).await?;
    sqlx::query(r#"delete from duty_officer.duty_assignment where id = $1"#)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    duty_events::publish_deleted(&auth, &row).await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
struct RepublishBody {
    from: String,
    to: String,
}

async fn republish(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<RepublishBody>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ROSTER_PERM).await?;
    let duties = duty_events::republish(&auth, &body.from, &body.to).await?;
    Ok(Json(json!({ "duties": duties })))
}
