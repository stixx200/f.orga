//! Organization writes: departments, stations, vehicles (Nest `OrganizationController`).
//!
//! `POST/PUT/DELETE /api/masterdata/{departments,stations,vehicles}` need `masterdata.organization.manage`,
//! department-scoped (new and deleted departments brigade-wide). Changes are written with their history entry
//! (`masterdata.department|station|vehicle`) in one transaction.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use axum_extra::extract::CookieJar;
use chrono::NaiveDate;
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{
    load_fields, record_created, record_deleted, record_updated, HistoryActor,
};
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::common::{
    audit, bad_request, conflict, forbidden_with, membership_rules, not_found, step_up_required, Scope,
    ORGANIZATION_MANAGE, ROLES_MANAGE,
};
use crate::form::{open, Form};
use crate::refs::{assert_organization_unused, OrgKind};
use crate::{department_json, station_json, vehicle_json};

const DEPARTMENT_TABLE: &str = "masterdata.department";
const STATION_TABLE: &str = "masterdata.station";
const VEHICLE_TABLE: &str = "masterdata.vehicle";
const DEPARTMENT_RENAMES: &[(&str, &str)] = &[("parentId", "parent"), ("commanderId", "commander")];
const STATION_RENAMES: &[(&str, &str)] = &[("departmentId", "department")];
const VEHICLE_RENAMES: &[(&str, &str)] = &[("departmentId", "department"), ("stationId", "station")];

const DEPARTMENT_TYPES: &[&str] =
    &["operational", "youth", "veterans", "children", "music", "special-service", "command"];
const SPECIAL_TASKS: &[&str] = &[
    "ambulance-service",
    "emergency-doctor-vehicle",
    "radiation-protection",
    "hazardous-materials",
    "height-rescue",
    "diving",
    "command-unit",
];
const STATISTICS_RELEVANT_TYPES: &[&str] = &["operational", "youth", "veterans", "music"];
const VEHICLE_STATUSES: &[&str] = &["in-service", "out-of-service", "retired"];

pub const DEPARTMENT_SELECT: &str = r#"select id, name, short_name, type, parent_id, special_tasks, commander_id,
       deputy_ids, statistics_relevant, population, version from masterdata.department"#;
pub const STATION_SELECT: &str = r#"select id, name, department_id, street, postal_code, city, permanently_staffed,
       notes, version from masterdata.station"#;
pub const VEHICLE_SELECT: &str = r#"select id, designation, radio_call_sign, license_plate, vehicle_type, department_id,
       station_id, seats, year_built, commissioned_on, decommissioned_on, cost_recovery_category, statistics_category,
       status, notes, version from masterdata.vehicle"#;

fn is_statistics_category(id: &str) -> bool {
    id.strip_prefix('F')
        .and_then(|n| n.parse::<u32>().ok())
        .is_some_and(|n| (63..=120).contains(&n) && id == format!("F{n}"))
}

fn parse_day(value: &Option<String>) -> Option<NaiveDate> {
    value.as_deref().and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
}

// ---------------------------------------------------------------------------------------------------------------
// Departments
// ---------------------------------------------------------------------------------------------------------------

struct DepartmentInput {
    name: String,
    short_name: String,
    dept_type: String,
    parent_id: Option<Uuid>,
    special_tasks: Vec<String>,
    commander_id: Option<Uuid>,
    deputy_ids: Vec<Uuid>,
    statistics_relevant: Option<bool>,
    population: Option<i32>,
}

fn parse_department(body: &Value) -> ApiResult<DepartmentInput> {
    let mut f = open(body)?;
    let input = DepartmentInput {
        name: f.string("name", None, true),
        short_name: f.string("shortName", None, true),
        dept_type: f.choice("type", DEPARTMENT_TYPES, None),
        parent_id: f.opt_uuid("parentId"),
        special_tasks: f.choices("specialTasks", SPECIAL_TASKS),
        commander_id: f.opt_uuid("commanderId"),
        deputy_ids: f.uuid_array("deputyIds", 10),
        statistics_relevant: f.opt_boolean("statisticsRelevant"),
        population: f.opt_int("population", 0, i32::MAX as i64),
    };
    f.done()?;
    Ok(input)
}

fn sorted(values: &[String]) -> Vec<String> {
    let mut v = values.to_vec();
    v.sort();
    v
}

pub async fn department_dto(conn: &mut PgConnection, id: Uuid) -> ApiResult<Value> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("{DEPARTMENT_SELECT} where id = $1")))
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(not_found)?;
    Ok(department_json(&row))
}

/// Validations of `departmentFields` in Nest, in the same order.
async fn check_department(
    conn: &mut PgConnection,
    input: &DepartmentInput,
    own_id: Option<Uuid>,
    max_deputies: usize,
) -> ApiResult<()> {
    if let (Some(parent), Some(own)) = (input.parent_id, own_id) {
        if parent == own {
            return Err(bad_request("masterdata.departmentOwnParent", json!({})));
        }
    }
    if let (Some(parent), Some(own)) = (input.parent_id, own_id) {
        // Refuses a parent that lies below the department (directly or further down).
        let rows = sqlx::query(r#"select id, parent_id from masterdata.department"#).fetch_all(&mut *conn).await?;
        let parents: std::collections::HashMap<Uuid, Option<Uuid>> =
            rows.iter().map(|r| (r.get("id"), r.get("parent_id"))).collect();
        let mut seen = std::collections::HashSet::new();
        let mut current = Some(parent);
        while let Some(id) = current {
            if id == own || !seen.insert(id) {
                return Err(bad_request("masterdata.departmentCycle", json!({})));
            }
            current = parents.get(&id).copied().flatten();
        }
    }
    // Short names appear wherever space is short, so they must tell the departments apart.
    let other = sqlx::query(
        r#"select name from masterdata.department
           where lower(short_name) = lower($1) and ($2::uuid is null or id <> $2) limit 1"#,
    )
    .bind(&input.short_name)
    .bind(own_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(other) = other {
        return Err(conflict(
            "masterdata.shortNameTaken",
            json!({ "shortName": input.short_name, "department": other.get::<String, _>("name") }),
        ));
    }
    if input.deputy_ids.len() > max_deputies {
        return Err(bad_request("masterdata.tooManyDeputies", json!({ "max": max_deputies })));
    }
    let mut person_ids: Vec<Uuid> = input.commander_id.into_iter().chain(input.deputy_ids.iter().copied()).collect();
    person_ids.sort();
    person_ids.dedup();
    if !person_ids.is_empty() {
        let found: i64 = sqlx::query_scalar(r#"select count(*) from masterdata.person where id = any($1)"#)
            .bind(&person_ids)
            .fetch_one(&mut *conn)
            .await?;
        if found as usize != person_ids.len() {
            return Err(bad_request("masterdata.unknownPerson", json!({})));
        }
    }
    if let Some(parent) = input.parent_id {
        require_department_exists(conn, parent).await?;
    }
    Ok(())
}

async fn require_department_exists(conn: &mut PgConnection, id: Uuid) -> ApiResult<()> {
    let exists: bool = sqlx::query_scalar(r#"select exists(select 1 from masterdata.department where id = $1)"#)
        .bind(id)
        .fetch_one(conn)
        .await?;
    if exists {
        Ok(())
    } else {
        Err(bad_request("masterdata.unknownDepartment", json!({ "departmentId": id.to_string() })))
    }
}

/// `POST /api/masterdata/departments`: new departments can only be created brigade-wide.
pub async fn create_department(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ORGANIZATION_MANAGE).await?;
    let input = parse_department(&body)?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    scope.require_brigade(ORGANIZATION_MANAGE)?;
    let rules = membership_rules(&auth.db.pool).await?;
    let mut tx = auth.db.pool.begin().await?;
    check_department(&mut tx, &input, None, rules.max_deputies).await?;
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into masterdata.department
           (id, name, short_name, type, parent_id, special_tasks, commander_id, deputy_ids, statistics_relevant,
            population, version)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 1)"#,
    )
    .bind(id)
    .bind(&input.name)
    .bind(&input.short_name)
    .bind(&input.dept_type)
    .bind(input.parent_id)
    .bind(json!(input.special_tasks))
    .bind(input.commander_id)
    .bind(json!(input.deputy_ids))
    .bind(input.statistics_relevant)
    .bind(input.population)
    .execute(&mut *tx)
    .await?;
    record_created(&mut tx, &HistoryActor::from(&user), DEPARTMENT_TABLE, id, None, DEPARTMENT_RENAMES).await?;
    let dto = department_dto(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `PUT /api/masterdata/departments/{id}`.
pub async fn update_department(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ORGANIZATION_MANAGE).await?;
    let mut input = parse_department(&body)?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    scope.require_in(ORGANIZATION_MANAGE, &id.to_string())?;
    let mut tx = auth.db.pool.begin().await?;
    let stored = sqlx::query(sqlx::AssertSqlSafe(format!("{DEPARTMENT_SELECT} where id = $1 for update")))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    let stored_type: String = stored.get("type");
    let stored_parent: Option<Uuid> = stored.get("parent_id");
    let stored_tasks: Vec<String> = serde_json::from_value(stored.get::<Value, _>("special_tasks")).unwrap_or_default();
    let stored_stats: Option<bool> = stored.get("statistics_relevant");
    let stored_population: Option<i32> = stored.get("population");
    // Structure and statistics are a matter of the whole brigade: with the permission for the own department only,
    // name, short name, commander and deputies may change.
    if !scope.is_brigade(ORGANIZATION_MANAGE) {
        let relevant = |value: Option<bool>, dept_type: &str| {
            value.unwrap_or_else(|| STATISTICS_RELEVANT_TYPES.contains(&dept_type))
        };
        let mut changed: Vec<&str> = vec![];
        if input.dept_type != stored_type {
            changed.push("type");
        }
        if input.parent_id != stored_parent {
            changed.push("parentId");
        }
        if sorted(&input.special_tasks) != sorted(&stored_tasks) {
            changed.push("specialTasks");
        }
        if relevant(input.statistics_relevant, &stored_type) != relevant(stored_stats, &stored_type) {
            changed.push("statisticsRelevant");
        }
        if input.population != stored_population {
            changed.push("population");
        }
        if !changed.is_empty() {
            return Err(forbidden_with(
                "masterdata.departmentFieldsBrigadeOnly",
                &[ORGANIZATION_MANAGE],
                json!({ "fields": changed }),
            ));
        }
        input.dept_type = stored_type.clone();
        input.parent_id = stored_parent;
        input.special_tasks = stored_tasks;
        input.statistics_relevant = stored_stats;
        input.population = stored_population;
    }
    // Sub-departments inherit the department-scoped roles of their parents: another parent widens or narrows them,
    // also for rights the user does not hold. So it needs the right to manage roles as well and is logged.
    let moved = input.parent_id != stored_parent;
    if moved && scope.step_up_blocks(&auth, ROLES_MANAGE).await? {
        return Err(step_up_required(&user));
    }
    if moved && !forga_core::auth::AuthState::can(&user, ROLES_MANAGE) {
        return Err(forbidden_with(
            "masterdata.departmentMoveNeedsRoles",
            &[ORGANIZATION_MANAGE, ROLES_MANAGE],
            json!({}),
        ));
    }
    let rules = membership_rules(&auth.db.pool).await?;
    check_department(&mut tx, &input, Some(id), rules.max_deputies).await?;
    let before = load_fields(&mut tx, DEPARTMENT_TABLE, id, DEPARTMENT_RENAMES, &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update masterdata.department
           set name = $2, short_name = $3, type = $4, parent_id = $5, special_tasks = $6, commander_id = $7,
               deputy_ids = $8, statistics_relevant = $9, population = $10, version = version + 1
           where id = $1"#,
    )
    .bind(id)
    .bind(&input.name)
    .bind(&input.short_name)
    .bind(&input.dept_type)
    .bind(input.parent_id)
    .bind(json!(input.special_tasks))
    .bind(input.commander_id)
    .bind(json!(input.deputy_ids))
    .bind(input.statistics_relevant)
    .bind(input.population)
    .execute(&mut *tx)
    .await?;
    record_updated(&mut tx, &HistoryActor::from(&user), DEPARTMENT_TABLE, id, None, &before, DEPARTMENT_RENAMES)
        .await?;
    let dto = department_dto(&mut tx, id).await?;
    tx.commit().await?;
    if moved {
        audit(
            &auth.db.pool,
            &user,
            "masterdata.department-moved",
            json!({
                "departmentId": id.to_string(),
                "name": input.name,
                "from": stored_parent.map(|p| p.to_string()),
                "to": input.parent_id.map(|p| p.to_string()),
            }),
        )
        .await?;
    }
    Ok(Json(dto))
}

/// `DELETE /api/masterdata/departments/{id}`: only an unused department (no sub-departments, memberships, stations,
/// vehicles, offices or references in other modules); otherwise `409` with the reason.
pub async fn delete_department(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ORGANIZATION_MANAGE).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    scope.require_brigade(ORGANIZATION_MANAGE)?;
    let mut tx = auth.db.pool.begin().await?;
    let exists: bool = sqlx::query_scalar(r#"select exists(select 1 from masterdata.department where id = $1)"#)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if !exists {
        return Err(not_found());
    }
    let blockers: [(&str, &str); 5] = [
        ("masterdata.departmentHasChildren", r#"select count(*) from masterdata.department where parent_id = $1"#),
        ("masterdata.departmentHasMembers", r#"select count(*) from masterdata.membership where department_id = $1"#),
        ("masterdata.departmentHasStations", r#"select count(*) from masterdata.station where department_id = $1"#),
        ("masterdata.departmentHasVehicles", r#"select count(*) from masterdata.vehicle where department_id = $1"#),
        (
            "masterdata.departmentHasOffices",
            r#"select count(*) from masterdata.office_assignment where department_id = $1::text"#,
        ),
    ];
    for (code, sql) in blockers {
        let count: i64 = sqlx::query_scalar(sql).bind(id).fetch_one(&mut *tx).await?;
        if count > 0 {
            return Err(conflict(code, json!({ "count": count })));
        }
    }
    assert_organization_unused(&auth.db.pool, OrgKind::Department, &id.to_string()).await?;
    sqlx::query(r#"delete from masterdata.department where id = $1"#).bind(id).execute(&mut *tx).await?;
    record_deleted(&mut tx, &HistoryActor::from(&user), DEPARTMENT_TABLE, id, None).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------------------------------------------
// Stations
// ---------------------------------------------------------------------------------------------------------------

struct StationInput {
    name: String,
    department_id: Uuid,
    street: String,
    postal_code: String,
    city: String,
    permanently_staffed: bool,
    notes: String,
}

fn parse_station(body: &Value) -> ApiResult<StationInput> {
    let mut f = open(body)?;
    let name = f.string("name", None, true);
    let department_id = f.uuid("departmentId");
    let input = StationInput {
        name,
        department_id: department_id.unwrap_or_default(),
        street: f.string("street", Some(""), false),
        postal_code: f.string("postalCode", Some(""), false),
        city: f.string("city", Some(""), false),
        permanently_staffed: f.boolean("permanentlyStaffed", false),
        notes: f.text("notes", ""),
    };
    f.done()?;
    Ok(input)
}

async fn station_dto(conn: &mut PgConnection, id: Uuid) -> ApiResult<Value> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("{STATION_SELECT} where id = $1")))
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(not_found)?;
    Ok(station_json(&row))
}

/// `POST /api/masterdata/stations`.
pub async fn create_station(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ORGANIZATION_MANAGE).await?;
    let input = parse_station(&body)?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    scope.require_in(ORGANIZATION_MANAGE, &input.department_id.to_string())?;
    let mut tx = auth.db.pool.begin().await?;
    require_department_exists(&mut tx, input.department_id).await?;
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into masterdata.station
           (id, name, department_id, street, postal_code, city, permanently_staffed, notes, version)
           values ($1, $2, $3, $4, $5, $6, $7, $8, 1)"#,
    )
    .bind(id)
    .bind(&input.name)
    .bind(input.department_id)
    .bind(&input.street)
    .bind(&input.postal_code)
    .bind(&input.city)
    .bind(input.permanently_staffed)
    .bind(&input.notes)
    .execute(&mut *tx)
    .await?;
    record_created(&mut tx, &HistoryActor::from(&user), STATION_TABLE, id, None, STATION_RENAMES).await?;
    let dto = station_dto(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `PUT /api/masterdata/stations/{id}`.
pub async fn update_station(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ORGANIZATION_MANAGE).await?;
    let input = parse_station(&body)?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let current: Uuid = sqlx::query_scalar(r#"select department_id from masterdata.station where id = $1 for update"#)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    scope.require_in(ORGANIZATION_MANAGE, &current.to_string())?;
    scope.require_in(ORGANIZATION_MANAGE, &input.department_id.to_string())?;
    require_department_exists(&mut tx, input.department_id).await?;
    let before = load_fields(&mut tx, STATION_TABLE, id, STATION_RENAMES, &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update masterdata.station
           set name = $2, department_id = $3, street = $4, postal_code = $5, city = $6, permanently_staffed = $7,
               notes = $8, version = version + 1
           where id = $1"#,
    )
    .bind(id)
    .bind(&input.name)
    .bind(input.department_id)
    .bind(&input.street)
    .bind(&input.postal_code)
    .bind(&input.city)
    .bind(input.permanently_staffed)
    .bind(&input.notes)
    .execute(&mut *tx)
    .await?;
    record_updated(&mut tx, &HistoryActor::from(&user), STATION_TABLE, id, None, &before, STATION_RENAMES).await?;
    let dto = station_dto(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `DELETE /api/masterdata/stations/{id}`: a station nobody refers to; vehicles of the station block the deletion.
pub async fn delete_station(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ORGANIZATION_MANAGE).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let department: Uuid =
        sqlx::query_scalar(r#"select department_id from masterdata.station where id = $1 for update"#)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(not_found)?;
    scope.require_in(ORGANIZATION_MANAGE, &department.to_string())?;
    let vehicles: i64 = sqlx::query_scalar(r#"select count(*) from masterdata.vehicle where station_id = $1"#)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if vehicles > 0 {
        return Err(conflict("masterdata.stationHasVehicles", json!({ "count": vehicles })));
    }
    assert_organization_unused(&auth.db.pool, OrgKind::Station, &id.to_string()).await?;
    sqlx::query(r#"delete from masterdata.station where id = $1"#).bind(id).execute(&mut *tx).await?;
    record_deleted(&mut tx, &HistoryActor::from(&user), STATION_TABLE, id, None).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------------------------------------------
// Vehicles
// ---------------------------------------------------------------------------------------------------------------

struct VehicleInput {
    /// Version the client loaded (optimistic locking).
    version: Option<i32>,
    designation: String,
    radio_call_sign: String,
    license_plate: String,
    vehicle_type: String,
    department_id: Uuid,
    station_id: Option<Uuid>,
    seats: Option<i32>,
    year_built: Option<i32>,
    commissioned_on: Option<String>,
    decommissioned_on: Option<String>,
    cost_recovery_category: Option<String>,
    statistics_category: Option<String>,
    status: String,
    notes: String,
}

fn parse_vehicle(body: &Value) -> ApiResult<VehicleInput> {
    let mut f: Form = open(body)?;
    let version = f.opt_int("version", 0, i32::MAX as i64);
    let designation = f.string("designation", None, true);
    let radio_call_sign = f.string("radioCallSign", Some(""), false);
    let license_plate = f.string("licensePlate", Some(""), false);
    let vehicle_type = f.string("vehicleType", None, true);
    let department_id = f.uuid("departmentId");
    let station_id = f.opt_uuid("stationId");
    let seats = f.opt_int("seats", 0, i32::MAX as i64);
    let year_built = f.opt_int("yearBuilt", 1900, 2200);
    let commissioned_on = f.opt_date("commissionedOn");
    let decommissioned_on = f.opt_date("decommissionedOn");
    let cost_recovery_category = f.opt_string("costRecoveryCategory");
    let statistics_category = f.opt_string("statisticsCategory");
    if let Some(category) = &statistics_category {
        if !is_statistics_category(category) {
            f.fail("statisticsCategory", "custom", "Unknown statistics category");
        }
    }
    let status = f.choice("status", VEHICLE_STATUSES, Some("in-service"));
    let notes = f.text("notes", "");
    f.done()?;
    Ok(VehicleInput {
        version,
        designation,
        radio_call_sign,
        license_plate,
        vehicle_type,
        department_id: department_id.unwrap_or_default(),
        station_id,
        seats,
        year_built,
        commissioned_on,
        decommissioned_on,
        cost_recovery_category,
        statistics_category,
        status,
        notes,
    })
}

async fn vehicle_dto(conn: &mut PgConnection, id: Uuid) -> ApiResult<Value> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("{VEHICLE_SELECT} where id = $1")))
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(not_found)?;
    Ok(vehicle_json(&row))
}

/// Seats and statistics category default to the values of the vehicle type (Nest `vehicleFields`).
async fn vehicle_defaults(conn: &mut PgConnection, input: &VehicleInput) -> ApiResult<(i32, String)> {
    let attributes: Option<Value> = sqlx::query_scalar(
        r#"select attributes from masterdata.catalog_entry where kind = 'vehicle-type' and key = $1"#,
    )
    .bind(&input.vehicle_type)
    .fetch_optional(&mut *conn)
    .await?;
    let attributes = attributes.ok_or_else(|| {
        bad_request("catalog.unknownKey", json!({ "kind": "vehicle-type", "key": input.vehicle_type }))
    })?;
    let statistics_category = input
        .statistics_category
        .clone()
        .or_else(|| attributes.get("statisticsCategory").and_then(Value::as_str).map(str::to_string))
        .filter(|c| !c.is_empty())
        .ok_or_else(|| bad_request("masterdata.statisticsCategoryRequired", json!({})))?;
    if let Some(station) = input.station_id {
        let exists: bool = sqlx::query_scalar(r#"select exists(select 1 from masterdata.station where id = $1)"#)
            .bind(station)
            .fetch_one(&mut *conn)
            .await?;
        if !exists {
            return Err(bad_request("masterdata.unknownStation", json!({ "stationId": station.to_string() })));
        }
    }
    require_department_exists(conn, input.department_id).await?;
    let seats = input
        .seats
        .unwrap_or_else(|| attributes.get("seats").and_then(Value::as_i64).unwrap_or(0) as i32);
    Ok((seats, statistics_category))
}

/// `POST /api/masterdata/vehicles`.
pub async fn create_vehicle(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ORGANIZATION_MANAGE).await?;
    let input = parse_vehicle(&body)?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    scope.require_in(ORGANIZATION_MANAGE, &input.department_id.to_string())?;
    let mut tx = auth.db.pool.begin().await?;
    let (seats, statistics_category) = vehicle_defaults(&mut tx, &input).await?;
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into masterdata.vehicle
           (id, designation, radio_call_sign, license_plate, vehicle_type, department_id, station_id, seats, year_built,
            commissioned_on, decommissioned_on, cost_recovery_category, statistics_category, status, notes, version)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, 1)"#,
    )
    .bind(id)
    .bind(&input.designation)
    .bind(&input.radio_call_sign)
    .bind(&input.license_plate)
    .bind(&input.vehicle_type)
    .bind(input.department_id)
    .bind(input.station_id)
    .bind(seats)
    .bind(input.year_built)
    .bind(parse_day(&input.commissioned_on))
    .bind(parse_day(&input.decommissioned_on))
    .bind(&input.cost_recovery_category)
    .bind(&statistics_category)
    .bind(&input.status)
    .bind(&input.notes)
    .execute(&mut *tx)
    .await?;
    record_created(&mut tx, &HistoryActor::from(&user), VEHICLE_TABLE, id, None, VEHICLE_RENAMES).await?;
    let dto = vehicle_dto(&mut tx, id).await?;
    tx.commit().await?;
    publish_vehicle_changed(&auth, id, "created").await;
    Ok(Json(dto))
}

/// Nest `MASTERDATA_EVENTS.vehicleChanged`: modules that mirror vehicles (equipment) follow the change.
async fn publish_vehicle_changed(auth: &AuthState, id: Uuid, change: &str) {
    forga_core::events::publish(
        &forga_core::events::EventContext::from(auth),
        forga_core::events::names::MASTERDATA_VEHICLE_CHANGED,
        json!({ "vehicleId": id.to_string(), "change": change }),
    )
    .await;
}

/// `PUT /api/masterdata/vehicles/{id}`.
pub async fn update_vehicle(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ORGANIZATION_MANAGE).await?;
    let input = parse_vehicle(&body)?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let (current, current_version): (Uuid, i32) =
        sqlx::query_as(r#"select department_id, version from masterdata.vehicle where id = $1 for update"#)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(not_found)?;
    scope.require_in(ORGANIZATION_MANAGE, &current.to_string())?;
    scope.require_in(ORGANIZATION_MANAGE, &input.department_id.to_string())?;
    forga_core::access::assert_version(current_version, input.version)?;
    let (seats, statistics_category) = vehicle_defaults(&mut tx, &input).await?;
    let before = load_fields(&mut tx, VEHICLE_TABLE, id, VEHICLE_RENAMES, &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update masterdata.vehicle
           set designation = $2, radio_call_sign = $3, license_plate = $4, vehicle_type = $5, department_id = $6,
               station_id = $7, seats = $8, year_built = $9, commissioned_on = $10, decommissioned_on = $11,
               cost_recovery_category = $12, statistics_category = $13, status = $14, notes = $15,
               version = version + 1
           where id = $1"#,
    )
    .bind(id)
    .bind(&input.designation)
    .bind(&input.radio_call_sign)
    .bind(&input.license_plate)
    .bind(&input.vehicle_type)
    .bind(input.department_id)
    .bind(input.station_id)
    .bind(seats)
    .bind(input.year_built)
    .bind(parse_day(&input.commissioned_on))
    .bind(parse_day(&input.decommissioned_on))
    .bind(&input.cost_recovery_category)
    .bind(&statistics_category)
    .bind(&input.status)
    .bind(&input.notes)
    .execute(&mut *tx)
    .await?;
    record_updated(&mut tx, &HistoryActor::from(&user), VEHICLE_TABLE, id, None, &before, VEHICLE_RENAMES).await?;
    let dto = vehicle_dto(&mut tx, id).await?;
    tx.commit().await?;
    publish_vehicle_changed(&auth, id, "updated").await;
    Ok(Json(dto))
}

/// `DELETE /api/masterdata/vehicles/{id}`: a vehicle that was never used; a used vehicle is retired instead
/// (`status: retired`).
pub async fn delete_vehicle(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ORGANIZATION_MANAGE).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let department: Uuid =
        sqlx::query_scalar(r#"select department_id from masterdata.vehicle where id = $1 for update"#)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(not_found)?;
    scope.require_in(ORGANIZATION_MANAGE, &department.to_string())?;
    assert_organization_unused(&auth.db.pool, OrgKind::Vehicle, &id.to_string()).await?;
    sqlx::query(r#"delete from masterdata.vehicle where id = $1"#).bind(id).execute(&mut *tx).await?;
    record_deleted(&mut tx, &HistoryActor::from(&user), VEHICLE_TABLE, id, None).await?;
    tx.commit().await?;
    // The photo of the vehicle goes with it (Nest `Attachments.removeAll`).
    sqlx::query(r#"delete from core.attachment where owner_type = 'masterdata.vehicle' and owner_id = $1"#)
        .bind(id.to_string())
        .execute(&auth.db.pool)
        .await?;
    publish_vehicle_changed(&auth, id, "deleted").await;
    Ok(StatusCode::NO_CONTENT)
}
