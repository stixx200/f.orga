//! Restriction of processing (Art. 18) and recorded information (Art. 13/14) of persons (Nest
//! `PersonPrivacyController`): `PUT/DELETE /persons/:id/restriction`, `GET /restricted`, `POST /information`.
//!
//! Both entities are historized (`privacy.restriction`, `privacy.information`), audit entries like Nest.
//! Digest deadlines for planned restriction ends (`RestrictionDeadlines`) are registered in
//! `lib::register_digest`.
//!
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Utc};
use forga_core::auth::AuthState;
use forga_core::digest::{DeadlineInput, Text};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::require_user;
use forga_core::history::{self, HistoryActor};
use forga_core::validate::{check_date, invalid, parse_body};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::write::{audit, authorize, bad, iso, is_uuid, PRIVACY_MANAGE};

const RESTRICTION_ENTITY: &str = "privacy.restriction";
const INFORMATION_ENTITY: &str = "privacy.information";
const REASONS: [&str; 5] = [
    "accuracy-contested",
    "unlawful-processing",
    "legal-claims",
    "objection-pending",
    "retention",
];
const VIA: [&str; 5] = ["letter", "in-person", "posting", "email", "other"];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route(
            "/api/privacy/persons/{person_id}/restriction",
            put(restrict).delete(lift),
        )
        .route("/api/privacy/restricted", get(restricted))
        .route("/api/privacy/uninformed", get(uninformed))
        .route("/api/privacy/information", post(record_information))
        .with_state(auth)
}

/// Nest `GET /uninformed`: persons without recorded information and without a linked user who
/// acknowledged the privacy notice; excludes left/anonymised/restricted persons.
async fn uninformed(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    // A read: no CSRF header needed (Nest checks it for changing requests only).
    let user = forga_core::guard::require_user(&auth, &jar, &headers).await?;
    forga_core::guard::require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let rows = sqlx::query(
        r#"select p.id::text as id, p.first_name, p.last_name, p.status, p.joined_on::text as joined_on,
                  (select m.department_id::text from masterdata.membership m
                     where m.person_id = p.id and (m."to" is null or m."to" >= current_date)
                     order by m."primary" desc, m."from" limit 1) as primary_department_id
           from masterdata.person p
           where p.status <> 'left'
             and p.anonymized_at is null
             and not exists (select 1 from privacy.restriction r where r.person_id = p.id::text)
             and not exists (select 1 from privacy.information i where i.person_id = p.id::text)
             and not exists (
               select 1 from core."user" u
               join privacy.notice_acknowledgement a on a.user_id = u.id::text
               where u.person_id = p.id::text
             )
           order by p.last_name, p.first_name"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<String, _>("id"),
                "firstName": r.get::<String, _>("first_name"),
                "lastName": r.get::<String, _>("last_name"),
                "status": r.get::<String, _>("status"),
                "primaryDepartmentId": r.get::<Option<String>, _>("primary_department_id"),
                "joinedOn": r.get::<Option<String>, _>("joined_on"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

/// Nest `RestrictionDeadlines`: planned ends of processing restrictions (`until` set) are tasks for
/// `privacy.manage`. No person name in the subject label — the person must not appear in deadlines/e-mails;
/// Art. 18 filtering in the digest core does not apply (`person_id` unset, subject is not a person type).
pub(crate) async fn deadlines(db: forga_core::db::Db) -> anyhow::Result<Vec<DeadlineInput>> {
    let rows = sqlx::query(
        r#"select person_id, until::text as until_text
           from privacy.restriction
           where until is not null"#,
    )
    .fetch_all(&db.pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let person_id: String = r.get("person_id");
            let until: String = r.get("until_text");
            DeadlineInput {
                id: format!("restriction-ends:{person_id}"),
                kind: "restriction-ends".into(),
                title: Text::new(
                    "Einschränkung der Verarbeitung endet: prüfen und aufheben",
                    "Restriction of processing ends: review and lift",
                ),
                subject_type: "privacy.processing-restriction".into(),
                subject_id: person_id.clone(),
                subject_label: until.clone(),
                due_on: until,
                lead_days: 14,
                department_ids: vec![],
                permissions: vec![PRIVACY_MANAGE.into()],
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: Some(format!("/masterdata/persons/{person_id}?tab=privacy")),
                held: true,
            }
        })
        .collect())
}

/// `ProcessingRestriction` of a row.
fn restriction_dto(row: &sqlx::postgres::PgRow) -> Value {
    json!({
        "restrictedAt": iso(row.get::<DateTime<Utc>, _>("restricted_at")),
        "reason": row.get::<String, _>("reason"),
        "until": row.get::<Option<String>, _>("until_text"),
        "requestId": row.get::<Option<String>, _>("request_id"),
    })
}

const RESTRICTION_COLUMNS: &str = "id, person_id, restricted_at, reason, until::text as until_text, request_id";

fn check_id(id: &str) -> ApiResult<()> {
    if is_uuid(id) {
        Ok(())
    } else {
        Err(bad("validation.failed"))
    }
}

async fn person_known(pool: &PgPool, id: &str) -> ApiResult<bool> {
    let Ok(uuid) = Uuid::parse_str(id) else { return Ok(false) };
    let found: Option<Uuid> = sqlx::query_scalar("select id from masterdata.person where id = $1")
        .bind(uuid)
        .fetch_optional(pool)
        .await?;
    Ok(found.is_some())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestrictionBody {
    reason: Option<String>,
    until: Option<String>,
    request_id: Option<String>,
}

/// `PUT /api/privacy/persons/{person_id}/restriction` – restricts the processing; a running restriction keeps its start.
async fn restrict(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    check_id(&id)?;
    let input: RestrictionBody = parse_body(body)?;
    let reason = input.reason.ok_or_else(|| invalid("reason", "Invalid input: expected string"))?;
    if !REASONS.contains(&reason.as_str()) {
        return Err(invalid("reason", "Invalid option"));
    }
    if let Some(until) = &input.until {
        check_date("until", until)?;
    }
    if let Some(request_id) = &input.request_id {
        if !is_uuid(request_id) {
            return Err(invalid("requestId", "Invalid UUID"));
        }
    }
    let pool = &auth.db.pool;
    if !person_known(pool, &id).await? {
        return Err(ForgaError::not_found());
    }
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    let existing: Option<Uuid> = sqlx::query_scalar("select id from privacy.restriction where person_id = $1 for update")
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?;
    match existing {
        Some(row_id) => {
            let before = history::load_fields(&mut tx, RESTRICTION_ENTITY, row_id, &[], &[])
                .await?
                .unwrap_or_default();
            sqlx::query("update privacy.restriction set reason = $2, until = $3::date, request_id = $4 where id = $1")
                .bind(row_id)
                .bind(&reason)
                .bind(input.until.as_deref())
                .bind(input.request_id.as_deref())
                .execute(&mut *tx)
                .await?;
            if history::record_updated(&mut tx, &actor, RESTRICTION_ENTITY, row_id, None, &before, &[]).await? {
                history::bump_version(&mut tx, "privacy.restriction", row_id).await?;
            }
        }
        None => {
            let row_id = Uuid::now_v7();
            sqlx::query(
                r#"insert into privacy.restriction (id, person_id, restricted_at, reason, until, request_id)
                   values ($1, $2, now(), $3, $4::date, $5)"#,
            )
            .bind(row_id)
            .bind(&id)
            .bind(&reason)
            .bind(input.until.as_deref())
            .bind(input.request_id.as_deref())
            .execute(&mut *tx)
            .await?;
            history::record_created(&mut tx, &actor, RESTRICTION_ENTITY, row_id, None, &[]).await?;
        }
    }
    tx.commit().await?;
    let mut details = json!({ "personId": id, "reason": reason });
    if let Some(until) = &input.until {
        details["until"] = json!(until);
    }
    if let Some(request_id) = &input.request_id {
        details["requestId"] = json!(request_id);
    }
    audit(pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "privacy.restricted", details).await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("select {RESTRICTION_COLUMNS} from privacy.restriction where person_id = $1")))
        .bind(&id)
        .fetch_one(pool)
        .await?;
    Ok(Json(restriction_dto(&row)))
}

/// `DELETE /api/privacy/persons/{person_id}/restriction` – lifts the restriction (idempotent, `204`).
async fn lift(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    check_id(&id)?;
    let pool = &auth.db.pool;
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    let existing: Option<Uuid> = sqlx::query_scalar("select id from privacy.restriction where person_id = $1 for update")
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row_id) = existing else {
        return Ok(StatusCode::NO_CONTENT);
    };
    sqlx::query("delete from privacy.restriction where id = $1")
        .bind(row_id)
        .execute(&mut *tx)
        .await?;
    history::record_deleted(&mut tx, &actor, RESTRICTION_ENTITY, row_id, None).await?;
    tx.commit().await?;
    audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.restriction-lifted",
        json!({ "personId": id }),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/privacy/restricted` – restricted persons by name.
async fn restricted(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    forga_core::guard::require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let rows = sqlx::query(
        r#"select r.id, r.person_id, r.restricted_at, r.reason, r.until::text as until_text, r.request_id,
                  p.first_name, p.last_name
           from privacy.restriction r
           join masterdata.person p on p.id::text = r.person_id
           order by lower(p.last_name), lower(p.first_name)"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.get::<String, _>("person_id"),
                "firstName": r.get::<String, _>("first_name"),
                "lastName": r.get::<String, _>("last_name"),
                "restriction": restriction_dto(r),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InformationBody {
    person_ids: Option<Vec<String>>,
    informed_on: Option<String>,
    via: Option<String>,
}

/// `POST /api/privacy/information` – records "information given on" for one or many persons.
async fn record_information(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let input: InformationBody = parse_body(body)?;
    let person_ids = input
        .person_ids
        .ok_or_else(|| invalid("personIds", "Invalid input: expected array"))?;
    if person_ids.is_empty() {
        return Err(invalid("personIds", "Too small: expected array to have >=1 items"));
    }
    if person_ids.len() > 5000 {
        return Err(invalid("personIds", "Too big: expected array to have <=5000 items"));
    }
    if person_ids.iter().any(|id| !is_uuid(id)) {
        return Err(invalid("personIds", "Invalid UUID"));
    }
    let informed_on = input
        .informed_on
        .ok_or_else(|| invalid("informedOn", "Invalid input: expected string"))?;
    check_date("informedOn", &informed_on)?;
    let via = input.via.ok_or_else(|| invalid("via", "Invalid input: expected string"))?;
    if !VIA.contains(&via.as_str()) {
        return Err(invalid("via", "Invalid option"));
    }
    let pool = &auth.db.pool;
    let uuids: Vec<Uuid> = person_ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
    let known: Vec<Uuid> = sqlx::query_scalar("select id from masterdata.person where id = any($1)")
        .bind(&uuids)
        .fetch_all(pool)
        .await?;
    let mut ids: Vec<String> = Vec::new();
    for id in &uuids {
        if known.contains(id) && !ids.contains(&id.to_string()) {
            ids.push(id.to_string());
        }
    }
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    for person_id in &ids {
        let existing: Option<Uuid> =
            sqlx::query_scalar("select id from privacy.information where person_id = $1 for update")
                .bind(person_id)
                .fetch_optional(&mut *tx)
                .await?;
        match existing {
            Some(row_id) => {
                let before = history::load_fields(&mut tx, INFORMATION_ENTITY, row_id, &[], &[])
                    .await?
                    .unwrap_or_default();
                sqlx::query("update privacy.information set informed_on = $2::date, via = $3 where id = $1")
                    .bind(row_id)
                    .bind(&informed_on)
                    .bind(&via)
                    .execute(&mut *tx)
                    .await?;
                if history::record_updated(&mut tx, &actor, INFORMATION_ENTITY, row_id, None, &before, &[]).await? {
                    history::bump_version(&mut tx, "privacy.information", row_id).await?;
                }
            }
            None => {
                let row_id = Uuid::now_v7();
                sqlx::query(
                    "insert into privacy.information (id, person_id, informed_on, via) values ($1, $2, $3::date, $4)",
                )
                .bind(row_id)
                .bind(person_id)
                .bind(&informed_on)
                .bind(&via)
                .execute(&mut *tx)
                .await?;
                history::record_created(&mut tx, &actor, INFORMATION_ENTITY, row_id, None, &[]).await?;
            }
        }
    }
    tx.commit().await?;
    let mut details = json!({ "count": ids.len(), "informedOn": informed_on, "via": via });
    if ids.len() == 1 {
        details["personId"] = json!(ids[0]);
    }
    audit(pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "privacy.information-recorded", details).await?;
    Ok(Json(json!({ "count": ids.len() })))
}
