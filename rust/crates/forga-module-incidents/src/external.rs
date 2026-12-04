//! Nest `ExternalController`: `POST /api/incidents/v1/incidents` for alarm fax / DIVERA / FE2.

use std::collections::HashMap;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Utc};
use forga_core::auth::AuthState;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history;
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::access::actor;
use crate::content::{PERSONNEL, REPORT, REPORT_RENAMES, VEHICLE};
use crate::events;
use crate::write::{create_incident_row, create_report, IncidentInput, NewIncident, Owner};

const CREATE: &str = "incidents.api.create";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/incidents/v1/incidents", post(upsert))
        .with_state(auth)
}

fn normalize(text: &str) -> String {
    let lower = text.to_lowercase();
    let trimmed = lower
        .strip_prefix("abteilung ")
        .or_else(|| lower.strip_prefix("abt. "))
        .or_else(|| lower.strip_prefix("abt."))
        .unwrap_or(&lower);
    trimmed
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, 'ä' | 'ö' | 'ü' | 'ß'))
        .collect()
}

async fn upsert(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, CREATE).await?;
    match apply(&auth, &user, &body).await {
        Ok(result) => Ok((StatusCode::OK, Json(result))),
        Err(error) if error.body.code == "incidents.dispatchNumberTaken" => {
            // Two systems sent the same incident: the other request created it, complete it now.
            Ok((StatusCode::OK, Json(apply(&auth, &user, &body).await?)))
        }
        Err(error) => Err(error),
    }
}

async fn apply(auth: &AuthState, user: &forga_core::auth::AuthedUser, body: &Value) -> ApiResult<Value> {
    let dispatch_number = body
        .get("dispatchNumber")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ForgaError::bad_request("validation.failed"))?
        .to_string();
    let alarm_keyword = body
        .get("alarmKeyword")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ForgaError::bad_request("validation.failed"))?
        .to_string();
    let alarm_message = body
        .get("alarmMessage")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let alarmed_at = body
        .get("alarmedAt")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc))
        .ok_or_else(|| ForgaError::bad_request("validation.failed"))?;
    let location = body.get("location").cloned().unwrap_or(json!({
        "street": "", "houseNumber": "", "postalCode": "", "city": "",
        "district": "", "object": "", "addition": "", "latitude": null, "longitude": null
    }));
    let departments_in: Vec<String> = body
        .get("departments")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let personnel_in = body.get("personnel").and_then(Value::as_array).cloned().unwrap_or_default();

    let dept_rows = sqlx::query(
        r#"select id::text as id, name, short_name, type, commander_id::text as commander_id
           from masterdata.department"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let vehicle_rows = sqlx::query(
        r#"select id::text as id, designation, radio_call_sign from masterdata.vehicle"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;

    let find_department = |value: &str| -> Option<&sqlx::postgres::PgRow> {
        let wanted = normalize(value);
        dept_rows.iter().find(|d| {
            d.get::<String, _>("id") == value
                || normalize(&d.get::<String, _>("name")) == wanted
                || normalize(&d.get::<String, _>("short_name")) == wanted
        })
    };
    let find_vehicle = |value: &str| -> Option<&sqlx::postgres::PgRow> {
        let wanted = normalize(value);
        vehicle_rows.iter().find(|v| {
            v.get::<String, _>("id") == value
                || normalize(&v.get::<String, _>("designation")) == wanted
                || normalize(&v.get::<Option<String>, _>("radio_call_sign").unwrap_or_default()) == wanted
        })
    };

    let mut warnings: Vec<Value> = Vec::new();
    let mut department_ids: Vec<String> = Vec::new();
    for value in &departments_in {
        match find_department(value) {
            Some(d) if d.get::<String, _>("type") == "operational" => department_ids.push(d.get("id")),
            Some(_) => warnings.push(json!({ "code": "incidents.departmentNotOperational", "value": value })),
            None => warnings.push(json!({ "code": "incidents.api.unknownDepartment", "value": value })),
        }
    }

    let actor = actor(user);
    let mut tx = auth.db.pool.begin().await?;
    let existing = sqlx::query(
        r#"select id, alarmed_at from incidents.incident where dispatch_number = $1"#,
    )
    .bind(&dispatch_number)
    .fetch_optional(&mut *tx)
    .await?;

    let (incident, created) = if let Some(row) = existing {
        (
            NewIncident {
                id: row.get("id"),
                alarmed_at: row.get("alarmed_at"),
            },
            false,
        )
    } else {
        let input = IncidentInput {
            dispatch_number: Some(dispatch_number.clone()),
            alarm_keyword,
            alarm_message,
            alarmed_at,
            location,
        };
        (create_incident_row(&mut tx, &actor, &input, "api").await?, true)
    };

    // Existing department reports; brigade-wide unit reports are left alone.
    let existing_reports = sqlx::query(
        r#"select id, department_id, managed_by from incidents.report where incident_id = $1"#,
    )
    .bind(incident.id)
    .fetch_all(&mut *tx)
    .await?;

    struct ReportState {
        id: Uuid,
        department_id: String,
        created: bool,
        updated: bool,
        managed_by: Option<String>,
    }
    let mut results: HashMap<String, ReportState> = HashMap::new();
    for r in &existing_reports {
        let Some(department_id) = r.get::<Option<String>, _>("department_id") else {
            continue;
        };
        results.insert(
            department_id.clone(),
            ReportState {
                id: r.get("id"),
                department_id,
                created: false,
                updated: false,
                managed_by: r.get("managed_by"),
            },
        );
    }

    for department_id in &department_ids {
        if results.contains_key(department_id) {
            continue;
        }
        let commander = dept_rows
            .iter()
            .find(|d| d.get::<String, _>("id") == *department_id)
            .and_then(|d| d.get::<Option<String>, _>("commander_id"));
        // Nest `external.controller`: `createReport` then `report.managedBy = 'api'` before flush —
        // create history includes managedBy; avoid a silent post-insert update without history.
        let report_id = create_report(
            &mut tx,
            &actor,
            &incident,
            Owner::Department(department_id),
            commander,
            Some("api"),
        )
        .await?;
        results.insert(
            department_id.clone(),
            ReportState {
                id: report_id,
                department_id: department_id.clone(),
                created: true,
                updated: false,
                managed_by: Some("api".into()),
            },
        );
    }

    for entry in &personnel_in {
        let Some(personnel_number) = entry.get("personnelNumber").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        let person = sqlx::query(
            r#"select id::text as id from masterdata.person where personnel_number = $1"#,
        )
        .bind(personnel_number)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(person) = person else {
            warnings.push(json!({ "code": "incidents.api.unknownPerson", "value": personnel_number }));
            continue;
        };
        let person_id: String = person.get("id");
        let department_value = entry.get("department").and_then(Value::as_str);
        let department_id = match department_value {
            Some(v) => find_department(v).map(|d| d.get::<String, _>("id")),
            None => department_ids.first().cloned(),
        };
        let Some(department_id) = department_id else {
            warnings.push(json!({
                "code": "incidents.api.unknownDepartment",
                "value": department_value.unwrap_or("")
            }));
            continue;
        };
        let Some(target) = results.get_mut(&department_id) else {
            warnings.push(json!({
                "code": "incidents.api.unknownDepartment",
                "value": department_value.unwrap_or("")
            }));
            continue;
        };
        if target.managed_by.as_deref() != Some("api") {
            continue;
        }
        let already: bool = sqlx::query_scalar(
            r#"select exists(select 1 from incidents.report_personnel where report_id = $1 and person_id = $2)"#,
        )
        .bind(target.id)
        .bind(&person_id)
        .fetch_one(&mut *tx)
        .await?;
        if already {
            continue;
        }
        let vehicle_value = entry.get("vehicle").and_then(Value::as_str);
        let vehicle_id = match vehicle_value {
            Some(v) => match find_vehicle(v) {
                Some(veh) => Some(veh.get::<String, _>("id")),
                None => {
                    warnings.push(json!({ "code": "incidents.api.unknownVehicle", "value": v }));
                    None
                }
            },
            None => None,
        };
        let function = entry.get("function").and_then(Value::as_str).map(str::to_string);
        let personnel_id = Uuid::now_v7();
        sqlx::query(
            r#"insert into incidents.report_personnel
               (id, report_id, person_id, guest_name, vehicle_id, standby_station_id, function,
                breathing_apparatus, chemical_suit, loss_of_earnings, during_working_hours,
                allowances, injured, killed, terminal_editable)
               values ($1, $2, $3, '', $4, null, $5, false, false, false, false, '[]'::jsonb, false, false, true)"#,
        )
        .bind(personnel_id)
        .bind(target.id)
        .bind(&person_id)
        .bind(&vehicle_id)
        .bind(&function)
        .execute(&mut *tx)
        .await?;
        history::record_created_skipping(
            &mut *tx,
            &actor,
            PERSONNEL,
            personnel_id,
            Some(history::HistoryParent::new(REPORT, target.id)),
            &[],
            &[],
        )
        .await?;

        if function.as_deref() == Some("group-leader") {
            let other_gl: bool = sqlx::query_scalar(
                r#"select exists(select 1 from incidents.report_personnel
                   where report_id = $1 and function = 'group-leader' and person_id <> $2)"#,
            )
            .bind(target.id)
            .bind(&person_id)
            .fetch_one(&mut *tx)
            .await?;
            if !other_gl {
                let before = history::load_fields(&mut *tx, REPORT, target.id, REPORT_RENAMES, &[])
                    .await?
                    .unwrap_or_default();
                // Nest flush dirties `Report.authorPersonId` → `@Version` bump (external.controller.ts).
                sqlx::query("update incidents.report set author_person_id = $2 where id = $1")
                    .bind(target.id)
                    .bind(&person_id)
                    .execute(&mut *tx)
                    .await?;
                if history::record_updated(&mut *tx, &actor, REPORT, target.id, None, &before, REPORT_RENAMES).await? {
                    history::bump_version(&mut *tx, REPORT, target.id).await?;
                }
            }
        }
        add_crew_vehicles(&mut tx, &actor, target.id).await?;
        if !target.created {
            target.updated = true;
        }
    }

    tx.commit().await?;
    if created {
        events::publish_created(auth, incident.id, "api", &[], None).await;
    }

    let reports: Vec<Value> = results
        .values()
        .map(|r| {
            json!({
                "id": r.id.to_string(),
                "departmentId": r.department_id,
                "created": r.created,
                "updated": r.updated,
            })
        })
        .collect();

    Ok(json!({
        "incidentId": incident.id.to_string(),
        "created": created,
        "reports": reports,
        "warnings": warnings,
    }))
}

/// Nest `addCrewVehicles`: vehicles of personnel that are not yet listed on the report.
async fn add_crew_vehicles(conn: &mut PgConnection, actor: &forga_core::history::HistoryActor, report_id: Uuid) -> ApiResult<()> {
    let listed: Vec<String> = sqlx::query_scalar(
        r#"select vehicle_id from incidents.report_vehicle where report_id = $1"#,
    )
    .bind(report_id)
    .fetch_all(&mut *conn)
    .await?;
    let needed: Vec<String> = sqlx::query_scalar(
        r#"select distinct vehicle_id from incidents.report_personnel
           where report_id = $1 and vehicle_id is not null"#,
    )
    .bind(report_id)
    .fetch_all(&mut *conn)
    .await?;
    for vehicle_id in needed {
        if listed.iter().any(|v| v == &vehicle_id) {
            continue;
        }
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into incidents.report_vehicle
               (id, report_id, vehicle_id, alarmed_at, departed_at, returned_at, kilometres)
               values ($1, $2, $3, null, null, null, null)"#,
        )
        .bind(id)
        .bind(report_id)
        .bind(&vehicle_id)
        .execute(&mut *conn)
        .await?;
        history::record_created_skipping(
            &mut *conn,
            actor,
            VEHICLE,
            id,
            Some(history::HistoryParent::new(REPORT, report_id)),
            &[],
            &[],
        )
        .await?;
    }
    Ok(())
}
