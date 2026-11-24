//! Masterdata HTTP routes (Phase 2 – read APIs aligned with Nest DTOs).

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

const STATISTICS_RELEVANT_TYPES: &[&str] = &["operational", "youth", "veterans", "music"];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/masterdata/departments", get(departments))
        .route("/api/masterdata/persons", get(persons))
        .route("/api/masterdata/catalog", get(catalog))
        .route("/api/masterdata/vehicles", get(vehicles))
        .route("/api/masterdata/stations", get(stations))
        .with_state(auth)
}

async fn departments(State(auth): State<AuthState>) -> ApiResult<Json<Value>> {
    let rows = sqlx::query(
        r#"select id, name, short_name, type, parent_id, special_tasks, commander_id, deputy_ids,
                  statistics_relevant, population, version
           from masterdata.department order by name"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let dept_type: String = r.get("type");
            let stats: Option<bool> = r.get("statistics_relevant");
            let statistics_relevant =
                stats.unwrap_or_else(|| STATISTICS_RELEVANT_TYPES.contains(&dept_type.as_str()));
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "name": r.get::<String, _>("name"),
                "shortName": r.get::<String, _>("short_name"),
                "type": dept_type,
                "parentId": opt_uuid(&r, "parent_id"),
                "specialTasks": r.get::<Value, _>("special_tasks"),
                "commanderId": opt_uuid(&r, "commander_id"),
                "deputyIds": r.get::<Value, _>("deputy_ids"),
                "statisticsRelevant": statistics_relevant,
                "population": r.get::<Option<i32>, _>("population"),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

async fn stations(State(auth): State<AuthState>) -> ApiResult<Json<Value>> {
    let rows = sqlx::query(
        r#"select id, name, department_id, street, postal_code, city, permanently_staffed, notes, version
           from masterdata.station order by name"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "name": r.get::<String, _>("name"),
                "departmentId": r.get::<Uuid, _>("department_id").to_string(),
                "street": r.get::<String, _>("street"),
                "postalCode": r.get::<String, _>("postal_code"),
                "city": r.get::<String, _>("city"),
                "permanentlyStaffed": r.get::<bool, _>("permanently_staffed"),
                "notes": r.get::<String, _>("notes"),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

async fn vehicles(State(auth): State<AuthState>) -> ApiResult<Json<Value>> {
    let rows = sqlx::query(
        r#"select id, designation, radio_call_sign, license_plate, vehicle_type, department_id, station_id,
                  seats, year_built, commissioned_on, decommissioned_on, cost_recovery_category,
                  statistics_category, status, notes, version
           from masterdata.vehicle order by designation"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "designation": r.get::<String, _>("designation"),
                "radioCallSign": r.get::<String, _>("radio_call_sign"),
                "licensePlate": r.get::<String, _>("license_plate"),
                "vehicleType": r.get::<String, _>("vehicle_type"),
                "departmentId": r.get::<Uuid, _>("department_id").to_string(),
                "stationId": opt_uuid(&r, "station_id"),
                "seats": r.get::<i32, _>("seats"),
                "yearBuilt": r.get::<Option<i32>, _>("year_built"),
                "commissionedOn": opt_date(&r, "commissioned_on"),
                "decommissionedOn": opt_date(&r, "decommissioned_on"),
                "costRecoveryCategory": r.get::<Option<String>, _>("cost_recovery_category"),
                "statisticsCategory": r.get::<String, _>("statistics_category"),
                "status": r.get::<String, _>("status"),
                "notes": r.get::<String, _>("notes"),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

async fn catalog(State(auth): State<AuthState>) -> ApiResult<Json<Value>> {
    let rows = sqlx::query(
        r#"select id, kind, key, name, sort_order, active, attributes, version
           from masterdata.catalog_entry order by kind, key"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "kind": r.get::<String, _>("kind"),
                "key": r.get::<String, _>("key"),
                "name": r.get::<Value, _>("name"),
                "sortOrder": r.get::<i32, _>("sort_order"),
                "active": r.get::<bool, _>("active"),
                "attributes": r.get::<Value, _>("attributes"),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

/// Person summary list (Nest `PersonSummary`), without left members by default.
async fn persons(State(auth): State<AuthState>) -> ApiResult<Json<Value>> {
    let rows = sqlx::query(
        r#"select p.id, p.personnel_number, p.first_name, p.last_name, p.status, p.phone_mobile, p.email,
                  (select m.department_id from masterdata.membership m
                     where m.person_id = p.id and (m."to" is null or m."to" >= current_date)
                     order by m."primary" desc, m."from" limit 1) as primary_department_id,
                  coalesce((select jsonb_agg(m.department_id order by m."from")
                     from masterdata.membership m
                     where m.person_id = p.id and (m."to" is null or m."to" >= current_date)), '[]'::jsonb) as department_ids,
                  (select r.rank from masterdata.rank_assignment r
                     where r.person_id = p.id
                     order by r.since desc limit 1) as rank,
                  coalesce((select jsonb_agg(q.qualification order by q.qualification)
                     from masterdata.person_qualification q
                     where q.person_id = p.id and (q.valid_until is null or q.valid_until >= current_date)), '[]'::jsonb) as qualifications
           from masterdata.person p
           where p.status <> 'left'
           order by p.last_name, p.first_name
           limit 2000"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "personnelNumber": r.get::<Option<String>, _>("personnel_number"),
                "firstName": r.get::<String, _>("first_name"),
                "lastName": r.get::<String, _>("last_name"),
                "status": r.get::<String, _>("status"),
                "rank": r.get::<Option<String>, _>("rank"),
                "primaryDepartmentId": opt_uuid(&r, "primary_department_id"),
                "departmentIds": r.get::<Value, _>("department_ids"),
                "qualifications": r.get::<Value, _>("qualifications"),
                "phoneMobile": r.get::<String, _>("phone_mobile"),
                "email": r.get::<String, _>("email"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

fn opt_uuid(row: &sqlx::postgres::PgRow, col: &str) -> Value {
    match row.try_get::<Option<Uuid>, _>(col) {
        Ok(Some(id)) => json!(id.to_string()),
        _ => Value::Null,
    }
}

fn opt_date(row: &sqlx::postgres::PgRow, col: &str) -> Value {
    match row.try_get::<Option<chrono::NaiveDate>, _>(col) {
        Ok(Some(d)) => json!(d.to_string()),
        _ => Value::Null,
    }
}
