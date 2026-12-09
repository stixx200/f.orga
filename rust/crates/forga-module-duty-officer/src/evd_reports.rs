//! EvD report / exemption surfaces (Nest `EvdReports` + `EvdIncidentsController`).
//!
//! Routes: `GET/POST …/duty-officer/incidents/:id` (+ `/exemption`, `/report`). Creating an EvD unit report
//! mirrors Nest `INCIDENTS_UNIT_REPORTS.createUnitReport` / `deleteUnitReport` against the shared schema.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Datelike, Duration, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::events::{self, names, EventContext};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor, HistoryParent};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

const UNIT: &str = "duty-officer";
const NUMBER_PREFIX: &str = "EvD";
const DUTY_OFFICER_FUNCTION: &str = "duty-officer";
const READ: &str = "duty-officer.read";
const WRITE: &str = "duty-officer.reports.write";
const MANAGE: &str = "duty-officer.reports.manage";
const REPORT: &str = "incidents.report";
const PERSONNEL: &str = "incidents.report_personnel";
const VEHICLE: &str = "incidents.report_vehicle";
const PARTY: &str = "incidents.involved_party";
const AGENCY: &str = "incidents.other_agency";
const EXEMPTION: &str = "duty_officer.incident_exemption";
const REPORT_RENAMES: &[(&str, &str)] = &[("incidentId", "incident")];
const CHILD_TABLES: &[&str] = &[PERSONNEL, VEHICLE, PARTY, AGENCY];
const REPORT_UNSET: &[&str] = &[
    "status",
    "locked",
    "lockedBy",
    "lockedAt",
    "returnComment",
    "departedAt",
    "arrivedAt",
    "endedAt",
    "situation",
    "actions",
    "cause",
    "incidentCommander",
    "equipment",
    "managedBy",
];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/duty-officer/incidents/{incident_id}", get(get_status))
        .route(
            "/api/duty-officer/incidents/{incident_id}/exemption",
            post(post_exemption),
        )
        .route(
            "/api/duty-officer/incidents/{incident_id}/report",
            post(post_report),
        )
        .with_state(auth)
}

fn denied(permissions: &[&str]) -> ForgaError {
    let mut error = ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden");
    error.body.permissions = Some(permissions.iter().map(|p| (*p).to_string()).collect());
    error
}

fn iso(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn berlin_year(at: DateTime<Utc>) -> i32 {
    at.with_timezone(&Berlin).year()
}

fn highest_number(numbers: &[String], prefix: &str) -> u32 {
    numbers
        .iter()
        .filter_map(|n| n.strip_prefix(prefix)?.parse::<u32>().ok())
        .max()
        .unwrap_or(0)
}

async fn audit(
    pool: &PgPool,
    action: &str,
    details: Value,
    user_id: Option<Uuid>,
    impersonator_id: Option<Uuid>,
) -> ApiResult<()> {
    sqlx::query(
        r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
           values ($1, now(), $2, $3, $4, $5)"#,
    )
    .bind(Uuid::now_v7())
    .bind(user_id.map(|u| u.to_string()))
    .bind(impersonator_id.map(|u| u.to_string()))
    .bind(action)
    .bind(details)
    .execute(pool)
    .await?;
    Ok(())
}

/// Active module with the setting "EvD-Bericht für jeden Einsatz anlegen".
pub async fn report_required(pool: &PgPool) -> ApiResult<bool> {
    let active: Option<bool> = sqlx::query_scalar("select active from core.module where id = 'duty-officer'")
        .fetch_optional(pool)
        .await?;
    if active == Some(false) {
        return Ok(false);
    }
    let settings = sqlx::query_scalar::<_, Value>("select value from core.setting where section = 'duty-officer.general'")
        .fetch_optional(pool)
        .await?
        .unwrap_or(json!({}));
    Ok(settings.get("reportRequired").and_then(Value::as_bool).unwrap_or(true))
}

/// Persons on duty at `at`, first duty kind of the settings first (Nest `DutyRosterService.onDutyAt`).
pub async fn on_duty_at(pool: &PgPool, at: DateTime<Utc>) -> ApiResult<Vec<String>> {
    let settings = sqlx::query_scalar::<_, Value>("select value from core.setting where section = 'duty-officer.general'")
        .fetch_optional(pool)
        .await?
        .unwrap_or(json!({}));
    let kinds: Vec<String> = settings
        .get("dutyKinds")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|k| k.get("key").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let order = |kind: &str| -> usize {
        kinds
            .iter()
            .position(|k| k == kind)
            .unwrap_or(usize::MAX)
    };
    let rows = sqlx::query(
        r#"select person_id, kind from duty_officer.duty_assignment
           where "from" <= $1 and "to" > $1
           order by "from" asc"#,
    )
    .bind(at)
    .fetch_all(pool)
    .await?;
    let mut ranked: Vec<(usize, String)> = rows
        .into_iter()
        .map(|r| (order(r.get::<String, _>("kind").as_str()), r.get("person_id")))
        .collect();
    ranked.sort_by_key(|(o, _)| *o);
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (_, person_id) in ranked {
        if seen.insert(person_id.clone()) {
            out.push(person_id);
        }
    }
    Ok(out)
}

async fn function_role(pool: &PgPool) -> ApiResult<Option<String>> {
    let exists: bool = sqlx::query_scalar(
        r#"select exists(select 1 from masterdata.catalog_entry
           where kind = 'function' and key = $1)"#,
    )
    .bind(DUTY_OFFICER_FUNCTION)
    .fetch_one(pool)
    .await?;
    Ok(if exists {
        Some(DUTY_OFFICER_FUNCTION.to_string())
    } else {
        None
    })
}

struct UnitReportSummary {
    report_id: Uuid,
    number: String,
    status: String,
    locked: bool,
    author_person_id: Option<String>,
}

fn summary_dto(s: &UnitReportSummary) -> Value {
    json!({
        "id": s.report_id.to_string(),
        "number": s.number,
        "status": s.status,
        "locked": s.locked,
        "authorPersonId": s.author_person_id,
    })
}

async fn load_unit_report(pool: &PgPool, incident_id: Uuid) -> ApiResult<Option<UnitReportSummary>> {
    let row = sqlx::query(
        r#"select id, number, status, locked, author_person_id
           from incidents.report where incident_id = $1 and unit = $2"#,
    )
    .bind(incident_id)
    .bind(UNIT)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| UnitReportSummary {
        report_id: r.get("id"),
        number: r.get("number"),
        status: r.get("status"),
        locked: r.get("locked"),
        author_person_id: r.get("author_person_id"),
    }))
}

async fn incident_row(pool: &PgPool, incident_id: Uuid) -> ApiResult<Option<(String, String, DateTime<Utc>)>> {
    let row = sqlx::query(
        r#"select dispatch_number, alarm_keyword, alarmed_at from incidents.incident where id = $1"#,
    )
    .bind(incident_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| (r.get("dispatch_number"), r.get("alarm_keyword"), r.get("alarmed_at"))))
}

/// Creates the EvD unit report when missing; returns the existing one otherwise (Nest `createUnitReport`).
async fn create_unit_report(
    pool: &PgPool,
    incident_id: Uuid,
    author_person_id: Option<&str>,
    personnel: &[(String, Option<String>)],
) -> ApiResult<UnitReportSummary> {
    if let Some(existing) = load_unit_report(pool, incident_id).await? {
        return Ok(existing);
    }
    let Some((_, _, alarmed_at)) = incident_row(pool, incident_id).await? else {
        return Err(ForgaError::not_found());
    };
    let year = berlin_year(alarmed_at);
    let prefix = format!("{NUMBER_PREFIX}-{year}-");
    let numbers: Vec<String> = sqlx::query_scalar(
        "select number from incidents.report where unit = $1 and number like $2",
    )
    .bind(UNIT)
    .bind(format!("{prefix}%"))
    .fetch_all(pool)
    .await?;
    let number = format!("{prefix}{:03}", highest_number(&numbers, &prefix) + 1);

    let any_department: bool = sqlx::query_scalar(
        "select exists(select 1 from incidents.report where incident_id = $1 and department_id is not null)",
    )
    .bind(incident_id)
    .fetch_one(pool)
    .await?;
    let has_primary: bool = sqlx::query_scalar(
        r#"select exists(select 1 from incidents.report where incident_id = $1 and "primary")"#,
    )
    .bind(incident_id)
    .fetch_one(pool)
    .await?;
    let makes_primary = !has_primary && !any_department;

    let mut tx = pool.begin().await?;
    // No report is added to an incident that is released for billing (the release is taken back first).
    let released: Option<DateTime<Utc>> = sqlx::query_scalar("select billing_released_at from incidents.incident where id = $1 for update")
        .bind(incident_id)
        .fetch_optional(&mut *tx)
        .await?
        .flatten();
    if released.is_some() {
        tx.rollback().await.ok();
        return Err(ForgaError::conflict("incidents.incidentBillingReleased"));
    }
    let id = Uuid::now_v7();
    let insert = sqlx::query(
        r#"insert into incidents.report
           (id, incident_id, department_id, unit, number, "primary", status, locked, author_person_id, alarmed_at,
            returned_at, end_confirmed, weather, acknowledgements, version)
           values ($1, $2, null, $3, $4, $5, 'draft', false, $6, $7, $8, false,
                   '{"influence": false, "conditions": []}'::jsonb, '[]'::jsonb, 1)"#,
    )
    .bind(id)
    .bind(incident_id)
    .bind(UNIT)
    .bind(&number)
    .bind(makes_primary)
    .bind(author_person_id)
    .bind(alarmed_at)
    .bind(alarmed_at + Duration::hours(1))
    .execute(&mut *tx)
    .await;
    if let Err(err) = insert {
        // Concurrent create: the other report counts (Nest UniqueConstraintViolationException).
        if let sqlx::Error::Database(db) = &err {
            if db.constraint() == Some("report_incident_id_unit_unique") {
                tx.rollback().await.ok();
                return load_unit_report(pool, incident_id)
                    .await?
                    .ok_or_else(ForgaError::not_found);
            }
        }
        return Err(err.into());
    }
    history::record_created_skipping(
        &mut *tx,
        &HistoryActor::system(),
        REPORT,
        id,
        None,
        REPORT_RENAMES,
        REPORT_UNSET,
    )
    .await?;

    for (person_id, function) in personnel {
        let pid = Uuid::now_v7();
        sqlx::query(
            r#"insert into incidents.report_personnel
               (id, report_id, person_id, guest_name, vehicle_id, standby_station_id, function, breathing_apparatus,
                breathing_minutes, chemical_suit, breathing_device, "from", "to", loss_of_earnings, during_working_hours,
                allowances, compensation_override, injured, killed, booked_via, booked_at, terminal_id, terminal_editable)
               values ($1, $2, $3, '', null, null, $4, false, null, false, null, null, null, false, false,
                       '[]'::jsonb, null, false, false, null, null, null, false)"#,
        )
        .bind(pid)
        .bind(id)
        .bind(person_id)
        .bind(function)
        .execute(&mut *tx)
        .await?;
        history::record_created(
            &mut *tx,
            &HistoryActor::system(),
            PERSONNEL,
            pid,
            Some(HistoryParent::new(REPORT, id)),
            &[("reportId", "report")],
        )
        .await?;
    }
    tx.commit().await?;

    let dispatch: String = sqlx::query_scalar("select dispatch_number from incidents.incident where id = $1")
        .bind(incident_id)
        .fetch_one(pool)
        .await?;
    audit(
        pool,
        "incidents.unit-report-created",
        json!({
            "reportId": id.to_string(),
            "reportNumber": number,
            "dispatchNumber": dispatch,
            "unit": UNIT,
        }),
        None,
        None,
    )
    .await?;

    Ok(UnitReportSummary {
        report_id: id,
        number,
        status: "draft".into(),
        locked: false,
        author_person_id: author_person_id.map(str::to_string),
    })
}

/// Nest `ReportsService.setPrimary(..., force)` with history entries for the primary flip
/// (MikroORM historized subscriber on Nest; Rust writes `core.history` explicitly).
async fn set_primary_tx(conn: &mut sqlx::PgConnection, report_id: Uuid, incident_id: Uuid) -> ApiResult<()> {
    let actor = HistoryActor::system();
    let already: bool = sqlx::query_scalar(r#"select "primary" from incidents.report where id = $1"#)
        .bind(report_id)
        .fetch_one(&mut *conn)
        .await?;
    if already {
        return Ok(());
    }
    let current = sqlx::query(r#"select id from incidents.report where incident_id = $1 and "primary" for update"#)
        .bind(incident_id)
        .fetch_optional(&mut *conn)
        .await?;
    if let Some(current) = &current {
        let current_id: Uuid = current.get("id");
        if current_id == report_id {
            return Ok(());
        }
        let before = history::load_fields(&mut *conn, REPORT, current_id, REPORT_RENAMES, &[])
            .await?
            .unwrap_or_default();
        sqlx::query(r#"update incidents.report set "primary" = false where id = $1"#)
            .bind(current_id)
            .execute(&mut *conn)
            .await?;
        if history::record_updated(&mut *conn, &actor, REPORT, current_id, None, &before, REPORT_RENAMES).await? {
            history::bump_version(&mut *conn, REPORT, current_id).await?;
        }
    }
    let before = history::load_fields(&mut *conn, REPORT, report_id, REPORT_RENAMES, &[])
        .await?
        .unwrap_or_default();
    sqlx::query(r#"update incidents.report set "primary" = true where id = $1"#)
        .bind(report_id)
        .execute(&mut *conn)
        .await?;
    if history::record_updated(&mut *conn, &actor, REPORT, report_id, None, &before, REPORT_RENAMES).await? {
        history::bump_version(&mut *conn, REPORT, report_id).await?;
    }
    Ok(())
}

/// Nest orphanRemoval + HistorySubscriber: one `deleted` entry per child before the report goes.
async fn delete_report_children(conn: &mut sqlx::PgConnection, actor: &HistoryActor, report_id: Uuid) -> ApiResult<()> {
    for table in CHILD_TABLES {
        let ids: Vec<Uuid> = sqlx::query_scalar(&format!("select id from {table} where report_id = $1"))
            .bind(report_id)
            .fetch_all(&mut *conn)
            .await?;
        for id in ids {
            history::record_deleted(conn, actor, table, id, Some(HistoryParent::new(REPORT, report_id))).await?;
            sqlx::query(&format!("delete from {table} where id = $1"))
                .bind(id)
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

/// Deletes the EvD draft (Nest `deleteUnitReport`); refused once submitted/released/locked.
/// Primary flip + child history + report delete run in one transaction (Nest one flush).
async fn delete_unit_report(auth: &AuthState, incident_id: Uuid) -> ApiResult<()> {
    let report = sqlx::query(
        r#"select id, number, status, locked, "primary" from incidents.report
           where incident_id = $1 and unit = $2"#,
    )
    .bind(incident_id)
    .bind(UNIT)
    .fetch_optional(&auth.db.pool)
    .await?;
    let Some(report) = report else {
        return Ok(());
    };
    let status: String = report.get("status");
    let locked: bool = report.get("locked");
    if status != "draft" || locked {
        return Err(ForgaError::conflict("incidents.unitReportNotDraft").with_params(json!({ "status": status })));
    }
    let report_id: Uuid = report.get("id");
    let number: String = report.get("number");
    let primary: bool = report.get("primary");
    let next = if primary {
        let next: Option<Uuid> = sqlx::query_scalar(
            r#"select id from incidents.report
               where incident_id = $1 and id <> $2
               order by number asc limit 1"#,
        )
        .bind(incident_id)
        .bind(report_id)
        .fetch_optional(&auth.db.pool)
        .await?;
        let Some(next) = next else {
            return Err(ForgaError::conflict("incidents.unitReportOnlyReport"));
        };
        Some(next)
    } else {
        None
    };
    let dispatch: String = sqlx::query_scalar("select dispatch_number from incidents.incident where id = $1")
        .bind(incident_id)
        .fetch_one(&auth.db.pool)
        .await?;

    let actor = HistoryActor::system();
    let mut tx = auth.db.pool.begin().await?;
    if let Some(next) = next {
        set_primary_tx(&mut *tx, next, incident_id).await?;
    }
    // Nest `em.remove(report).flush()` → orphanRemoval children get HistorySubscriber `deleted`.
    delete_report_children(&mut *tx, &actor, report_id).await?;
    history::record_deleted(&mut *tx, &actor, REPORT, report_id, None).await?;
    sqlx::query("delete from incidents.report where id = $1")
        .bind(report_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    audit(
        &auth.db.pool,
        "incidents.report-deleted",
        json!({
            "reportId": report_id.to_string(),
            "reportNumber": number,
            "dispatchNumber": dispatch,
        }),
        None,
        None,
    )
    .await?;
    events::publish(
        &EventContext::from(auth),
        names::INCIDENTS_REPORT_UNLOCKED,
        json!({
            "reportId": report_id.to_string(),
            "incidentId": incident_id.to_string(),
            "reason": "deleted",
        }),
    )
    .await;
    Ok(())
}

/// Creates the EvD report with the duty officer on duty (or the fallback author).
pub async fn create_evd_report(
    pool: &PgPool,
    incident_id: Uuid,
    alarmed_at: DateTime<Utc>,
    fallback_author: Option<&str>,
) -> ApiResult<()> {
    let on_duty = on_duty_at(pool, alarmed_at).await?;
    let officer = on_duty.first().map(String::as_str);
    let role = function_role(pool).await?;
    let personnel: Vec<(String, Option<String>)> = officer
        .map(|id| vec![(id.to_string(), role)])
        .unwrap_or_default();
    let author = officer.or(fallback_author);
    create_unit_report(pool, incident_id, author, &personnel).await?;
    Ok(())
}

/// Nest `EvdReports.status` → `IncidentDutyOfficer`.
pub async fn status(pool: &PgPool, incident_id: Uuid) -> ApiResult<Value> {
    let Some((.., alarmed_at)) = incident_row(pool, incident_id).await? else {
        return Err(ForgaError::not_found());
    };
    let required = report_required(pool).await?;
    let report = load_unit_report(pool, incident_id).await?;
    let exemption = sqlx::query(
        r#"select reason, "by", at from duty_officer.incident_exemption where incident_id = $1"#,
    )
    .bind(incident_id)
    .fetch_optional(pool)
    .await?;
    let expected_row: bool = sqlx::query_scalar(
        "select exists(select 1 from duty_officer.expected_report where incident_id = $1)",
    )
    .bind(incident_id)
    .fetch_one(pool)
    .await?;
    let on_duty = on_duty_at(pool, alarmed_at).await?;
    let is_expected = required && expected_row && exemption.is_none();
    Ok(json!({
        "incidentId": incident_id.to_string(),
        "reportRequired": required,
        "expected": is_expected,
        "report": report.as_ref().map(summary_dto),
        "exemption": exemption.as_ref().map(|e| json!({
            "reason": e.get::<String, _>("reason"),
            "by": e.get::<String, _>("by"),
            "at": iso(e.get("at")),
        })),
        "onDuty": on_duty,
        "missing": is_expected && report.is_none(),
    }))
}

/// Nest `onIncidentCreated`: upsert expected report and create the EvD unit report.
pub async fn on_incident_created(ctx: &EventContext, payload: &Value) -> anyhow::Result<()> {
    let created_via = payload.get("createdVia").and_then(Value::as_str).unwrap_or("");
    if created_via == "import" {
        return Ok(());
    }
    let incident_id = payload
        .get("incidentId")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("incidentId missing"))?;
    let incident_id = Uuid::parse_str(incident_id)?;
    let units = payload
        .get("units")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let requested = units.iter().any(|u| u.as_str() == Some(UNIT));
    if !requested && !report_required(ctx.pool()).await.map_err(|e| anyhow::anyhow!("{}", e.body.code))? {
        return Ok(());
    }
    if !requested {
        let exempted: bool = sqlx::query_scalar(
            "select exists(select 1 from duty_officer.incident_exemption where incident_id = $1)",
        )
        .bind(incident_id)
        .fetch_one(ctx.pool())
        .await?;
        if exempted {
            return Ok(());
        }
    }
    sqlx::query(
        r#"insert into duty_officer.expected_report (incident_id, created_at)
           values ($1, now())
           on conflict (incident_id) do update set created_at = excluded.created_at"#,
    )
    .bind(incident_id)
    .execute(ctx.pool())
    .await?;

    let alarmed_at = payload
        .get("alarmedAt")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("alarmedAt missing"))?;
    let alarmed_at = DateTime::parse_from_rfc3339(alarmed_at)?.with_timezone(&Utc);
    let fallback = payload
        .get("requestedByPersonId")
        .and_then(Value::as_str);
    create_evd_report(ctx.pool(), incident_id, alarmed_at, fallback)
        .await
        .map_err(|e| anyhow::anyhow!("create EvD report: {}", e.body.code))?;
    Ok(())
}

async fn exempt_incident(auth: &AuthState, user: &AuthedUser, incident_id: Uuid, reason: &str) -> ApiResult<Value> {
    let Some((dispatch, _, _)) = incident_row(&auth.db.pool, incident_id).await? else {
        return Err(ForgaError::not_found());
    };
    delete_unit_report(auth, incident_id).await?;
    let existing: Option<Uuid> = sqlx::query_scalar(
        "select id from duty_officer.incident_exemption where incident_id = $1",
    )
    .bind(incident_id)
    .fetch_optional(&auth.db.pool)
    .await?;
    let actor = HistoryActor::from(user);
    let mut tx = auth.db.pool.begin().await?;
    if let Some(id) = existing {
        let before = history::load_fields(&mut tx, EXEMPTION, id, &[], &[])
            .await?
            .unwrap_or_default();
        sqlx::query(
            r#"update duty_officer.incident_exemption
               set reason = $2, "by" = $3, at = now()
               where id = $1"#,
        )
        .bind(id)
        .bind(reason)
        .bind(&user.display_name)
        .execute(&mut *tx)
        .await?;
        if history::record_updated(&mut tx, &actor, EXEMPTION, id, None, &before, &[]).await? {
            history::bump_version(&mut tx, EXEMPTION, id).await?;
        }
    } else {
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into duty_officer.incident_exemption (id, incident_id, reason, "by", at, version)
               values ($1, $2, $3, $4, now(), 1)"#,
        )
        .bind(id)
        .bind(incident_id)
        .bind(reason)
        .bind(&user.display_name)
        .execute(&mut *tx)
        .await?;
        history::record_created(&mut tx, &actor, EXEMPTION, id, None, &[]).await?;
    }
    tx.commit().await?;
    audit(
        &auth.db.pool,
        "duty-officer.exempted",
        json!({ "incidentId": incident_id.to_string(), "dispatchNumber": dispatch, "reason": reason }),
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    status(&auth.db.pool, incident_id).await
}

async fn restore_incident(auth: &AuthState, user: &AuthedUser, incident_id: Uuid) -> ApiResult<Value> {
    let Some((dispatch, _, alarmed_at)) = incident_row(&auth.db.pool, incident_id).await? else {
        return Err(ForgaError::not_found());
    };
    let existing: Option<Uuid> = sqlx::query_scalar(
        "select id from duty_officer.incident_exemption where incident_id = $1",
    )
    .bind(incident_id)
    .fetch_optional(&auth.db.pool)
    .await?;
    let actor = HistoryActor::from(user);
    let mut tx = auth.db.pool.begin().await?;
    if let Some(id) = existing {
        history::record_deleted(&mut tx, &actor, EXEMPTION, id, None).await?;
    }
    sqlx::query("delete from duty_officer.incident_exemption where incident_id = $1")
        .bind(incident_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        r#"insert into duty_officer.expected_report (incident_id, created_at)
           values ($1, now())
           on conflict (incident_id) do update set created_at = excluded.created_at"#,
    )
    .bind(incident_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    create_evd_report(&auth.db.pool, incident_id, alarmed_at, None).await?;
    audit(
        &auth.db.pool,
        "duty-officer.report-restored",
        json!({ "incidentId": incident_id.to_string(), "dispatchNumber": dispatch }),
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    status(&auth.db.pool, incident_id).await
}

async fn get_status(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(incident_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    if ![READ, WRITE, MANAGE].iter().any(|p| AuthState::can(&user, p)) {
        return Err(denied(&[READ]));
    }
    Ok(Json(status(&auth.db.pool, incident_id).await?))
}

#[derive(Debug, Deserialize)]
struct ExemptionBody {
    reason: String,
}

async fn post_exemption(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(incident_id): Path<Uuid>,
    Json(body): Json<ExemptionBody>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, MANAGE).await?;
    let reason = body.reason.trim();
    if reason.is_empty() {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    Ok(Json(exempt_incident(&auth, &user, incident_id, reason).await?))
}

async fn post_report(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(incident_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, MANAGE).await?;
    Ok(Json(restore_incident(&auth, &user, incident_id).await?))
}
