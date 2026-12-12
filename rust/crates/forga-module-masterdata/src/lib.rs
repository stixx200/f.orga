//! Masterdata HTTP routes (Phase 2 – read APIs aligned with Nest DTOs).

mod audit_references;
pub mod catalog_write;
pub mod common;
pub mod courses;
mod digest;
pub mod driver_licenses;
mod export;
pub mod form;
pub mod groups;
pub mod import_career;
pub mod import_persons;
mod lists;
pub mod organization;
pub mod organization_chart;
mod organization_chart_import;
mod person_data;
mod person_devices;
mod person_fields;
pub mod persons_career;
pub mod persons_write;
pub mod refs;
mod search;
pub mod self_me;

/// Registers masterdata + driver-licence deadlines with the weekly digest.
/// One photo per vehicle (Nest `MasterdataModule.onModuleInit`): everyone who sees vehicles sees it, the vehicle
/// manager of its department changes it.
pub fn register_attachments() {
    use forga_core::access::can_in;
    use forga_core::auth::AuthState;

    forga_core::attachments::register(
        "masterdata.vehicle",
        |auth, _user, id| {
            Box::pin(async move {
                let Ok(uuid) = Uuid::parse_str(&id) else { return false };
                sqlx::query_scalar::<_, bool>("select exists(select 1 from masterdata.vehicle where id = $1)")
                    .bind(uuid)
                    .fetch_one(&auth.db.pool)
                    .await
                    .unwrap_or(false)
            })
        },
        |auth: AuthState, user, id| {
            Box::pin(async move {
                let Ok(uuid) = Uuid::parse_str(&id) else { return false };
                let department: Option<String> =
                    sqlx::query_scalar("select department_id::text from masterdata.vehicle where id = $1")
                        .bind(uuid)
                        .fetch_optional(&auth.db.pool)
                        .await
                        .ok()
                        .flatten();
                department.is_some_and(|d| can_in(&user, common::ORGANIZATION_MANAGE, &d))
            })
        },
        Some(1),
        true,
    );
}

pub fn register_digest() {
    digest::register_digest();
}

/// Registers masterdata `describePerson` / erasure handlers.
pub fn register_person_data() {
    person_data::register_person_data();
}

/// Registers persons + vehicles with the global search (Nest `SearchRegistry`).
pub fn register_search() {
    search::register_search();
}

/// Nest `ExportRegistry.register('masterdata', …)`.
pub fn register_export() {
    export::register_export();
}

/// Registers masterdata ListRegistry templates.
pub fn register_lists() {
    lists::register_lists();
    forga_core::license_lookup::register_dues(|pool, id| async move {
        driver_licenses::person_dues(&pool, &id).await.map_err(|e| anyhow::anyhow!("{e:?}"))
    });
    forga_core::license_lookup::register_self_check(|pool, id| async move {
        driver_licenses::person_self_check(&pool, &id).await.map_err(|e| anyhow::anyhow!("{e:?}"))
    });
}

/// Registers masterdata audit reference resolvers.
pub fn register_audit_references() {
    audit_references::register_audit_references();
}

/// Nest `HistoryAccessRegistry` registrations for masterdata entities.
pub fn register_history() {
    use forga_core::history_api::{self, HistoryAccess};
    use sqlx::Row;
    use uuid::Uuid;

    use crate::common::{Scope, LICENSES_CHECK, PERSONS_READ, PERSONS_SENSITIVE};
    use crate::persons_write::{can_person, MembershipRow, PersonState};

    /// Nest `SENSITIVE_PERSON_FIELDS` (camelCase history keys) plus the rest-period entity mask.
    const SENSITIVE_PERSON_FIELDS: &[&str] = &[
        "birthDate",
        "birthPlace",
        "employer",
        "bank",
        "notes",
        "exitReason",
        "restPeriods",
    ];

    history_api::register_permission("masterdata.catalog_entry", "masterdata.catalogs.manage");
    history_api::register_permission("masterdata.department", "masterdata.organization.manage");
    history_api::register_permission("masterdata.station", "masterdata.organization.manage");
    history_api::register_permission("masterdata.vehicle", "masterdata.organization.manage");
    history_api::register_permission("masterdata.course", "masterdata.courses.plan");
    history_api::register("masterdata.person", |auth, user, id| async move {
        // Nest: `persons.can(READ, person)` then mask via `can(SENSITIVE)` / `can(CHECK)`.
        let Ok(uuid) = Uuid::parse_str(&id) else {
            return Ok(HistoryAccess {
                allowed: false,
                hidden_fields: vec![],
            });
        };
        let scope = Scope::load(&auth.db.pool, &user).await?;
        let status: Option<String> =
            sqlx::query_scalar(r#"select status from masterdata.person where id = $1"#)
                .bind(uuid)
                .fetch_optional(&auth.db.pool)
                .await?;
        let Some(status) = status else {
            return Ok(HistoryAccess {
                allowed: false,
                hidden_fields: vec![],
            });
        };
        let membership_rows = sqlx::query(
            r#"select department_id, "from"::text as "from", "to"::text as "to", "primary"
               from masterdata.membership where person_id = $1"#,
        )
        .bind(uuid)
        .fetch_all(&auth.db.pool)
        .await?;
        let memberships: Vec<MembershipRow> = membership_rows
            .into_iter()
            .map(|r| MembershipRow {
                department_id: r.get("department_id"),
                from: r.get("from"),
                to: r.get("to"),
                primary: r.get("primary"),
            })
            .collect();
        let person = PersonState {
            status,
            birth_date: None,
            joined_on: None,
            version: 0,
            memberships,
        };
        if !can_person(&scope, PERSONS_READ, &person) {
            return Ok(HistoryAccess {
                allowed: false,
                hidden_fields: vec![],
            });
        }
        let mut hidden = Vec::new();
        if !can_person(&scope, PERSONS_SENSITIVE, &person) {
            hidden.extend(SENSITIVE_PERSON_FIELDS.iter().map(|s| (*s).to_string()));
            hidden.push("masterdata.rest_period".into());
        }
        if !can_person(&scope, LICENSES_CHECK, &person) {
            hidden.push("masterdata.driver_license_request".into());
        }
        Ok(HistoryAccess {
            allowed: true,
            hidden_fields: hidden,
        })
    });
}

use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use forga_core::access::Grant;
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use forga_core::guard::require_user;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use common::{Scope, PERSONS_READ};

const DIRECTORY: &str = "masterdata.persons.directory";
const STATISTICS_RELEVANT_TYPES: &[&str] = &["operational", "youth", "veterans", "music"];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route(
            "/api/masterdata/departments",
            get(departments).post(organization::create_department),
        )
        .route(
            "/api/masterdata/departments/{id}",
            put(organization::update_department).delete(organization::delete_department),
        )
        .route("/api/masterdata/persons", get(persons).post(persons_write::create_person))
        .route(
            "/api/masterdata/persons/honors/certificates",
            get(persons_career::honor_certificate_count),
        )
        .route(
            "/api/masterdata/persons/honors/certificates.pdf",
            get(persons_career::honor_certificates_pdf),
        )
        .route(
            "/api/masterdata/persons/{id}",
            get(persons_career::get_person).put(persons_write::update_person),
        )
        .route("/api/masterdata/persons/{id}/memberships", put(persons_write::set_memberships))
        .route(
            "/api/masterdata/persons/{id}/qualifications",
            post(persons_career::add_qualification),
        )
        .route(
            "/api/masterdata/persons/{id}/qualifications/{entry_id}",
            delete(persons_career::remove_qualification),
        )
        .route("/api/masterdata/persons/{id}/ranks", post(persons_career::add_rank))
        .route(
            "/api/masterdata/persons/{id}/ranks/{entry_id}",
            delete(persons_career::remove_rank),
        )
        .route("/api/masterdata/persons/{id}/offices", post(persons_career::add_office))
        .route(
            "/api/masterdata/persons/{id}/offices/{entry_id}",
            put(persons_career::update_office).delete(persons_career::remove_office),
        )
        .route(
            "/api/masterdata/persons/{id}/rest-periods",
            post(persons_career::add_rest_period),
        )
        .route(
            "/api/masterdata/persons/{id}/rest-periods/{entry_id}",
            put(persons_career::update_rest_period).delete(persons_career::remove_rest_period),
        )
        .route("/api/masterdata/persons/{id}/honors", post(persons_career::add_honor))
        .route(
            "/api/masterdata/persons/{id}/honors/{entry_id}",
            delete(persons_career::remove_honor),
        )
        .route("/api/masterdata/persons/{id}/probation", put(persons_career::change_probation))
        .route("/api/masterdata/persons/{id}/admission", post(persons_career::admit))
        .route("/api/masterdata/persons/{id}/status", post(persons_career::change_status))
        .route(
            "/api/masterdata/persons/{id}/transfer-to-operational",
            post(persons_career::transfer_to_operational),
        )
        .route(
            "/api/masterdata/persons/{id}/transfer-to-veterans",
            post(persons_career::transfer_to_veterans),
        )
        .route(
            "/api/masterdata/persons/{id}/leave",
            post(persons_career::leave),
        )
        .route(
            "/api/masterdata/persons/{id}/course-attendances",
            get(courses::list_attendances).post(courses::add_attendance),
        )
        .route(
            "/api/masterdata/persons/{id}/course-attendances/{attendance_id}",
            delete(courses::remove_attendance),
        )
        .route(
            "/api/masterdata/persons/{id}/driver-license",
            get(driver_licenses::file),
        )
        .route(
            "/api/masterdata/persons/{id}/driver-license/checks",
            post(driver_licenses::record_check),
        )
        .route(
            "/api/masterdata/persons/{id}/driver-license/checks/{check_id}/cancel",
            post(driver_licenses::cancel_check),
        )
        .route(
            "/api/masterdata/persons/{id}/driver-license/requests",
            post(driver_licenses::request_license),
        )
        .route(
            "/api/masterdata/persons/{id}/driver-license/requests/{request_id}/withdraw",
            post(driver_licenses::withdraw_request),
        )
        .route(
            "/api/masterdata/persons/{id}/driver-license/tokens",
            post(driver_licenses::register_token),
        )
        .route(
            "/api/masterdata/persons/{id}/driver-license/tokens/{token_id}/revoke",
            post(driver_licenses::revoke_token),
        )
        .route("/api/masterdata/catalog", get(catalog).post(catalog_write::create_entry))
        .route(
            "/api/masterdata/catalog/templates/bw",
            post(catalog_write::apply_bw_template),
        )
        .route(
            "/api/masterdata/catalog/{id}",
            put(catalog_write::update_entry).delete(catalog_write::delete_entry),
        )
        .route(
            "/api/masterdata/vehicle-statistics-categories",
            get(catalog_write::vehicle_statistics_categories),
        )
        .route("/api/masterdata/vehicles", get(vehicles).post(organization::create_vehicle))
        .route(
            "/api/masterdata/vehicles/{id}",
            put(organization::update_vehicle).delete(organization::delete_vehicle),
        )
        .route(
            "/api/masterdata/organization-chart",
            get(organization_chart::get_chart)
                .put(organization_chart::put_chart)
                .delete(organization_chart::delete_chart),
        )
        .route(
            "/api/masterdata/organization-chart/import",
            post(organization_chart::import_chart).layer(axum::extract::DefaultBodyLimit::max(6 * 1024 * 1024)),
        )
        .route("/api/masterdata/stations", get(stations).post(organization::create_station))
        .route(
            "/api/masterdata/stations/{id}",
            put(organization::update_station).delete(organization::delete_station),
        )
        .route("/api/masterdata/groups/mine", get(groups::mine))
        .route(
            "/api/masterdata/groups",
            get(groups::list).post(groups::create),
        )
        .route(
            "/api/masterdata/groups/{id}",
            put(groups::update).delete(groups::remove),
        )
        .route("/api/masterdata/me", get(self_me::get_me).put(self_me::update_me))
        .route("/api/masterdata/me/driver-license", get(driver_licenses::mine))
        .route("/api/masterdata/driver-licenses", get(driver_licenses::overview))
        .route(
            "/api/masterdata/courses/templates/bw",
            post(courses::apply_bw_template),
        )
        .route(
            "/api/masterdata/courses",
            get(courses::list_courses).post(courses::create_course),
        )
        .route("/api/masterdata/courses/{id}", put(courses::update_course))
        .route("/api/masterdata/course-results", post(courses::record_results))
        .route(
            "/api/masterdata/course-runs",
            get(courses::list_runs).post(courses::create_run),
        )
        .route(
            "/api/masterdata/course-runs/{id}",
            put(courses::update_run).delete(courses::remove_run),
        )
        .route(
            "/api/masterdata/course-nominations/bulk",
            post(courses::nominate_bulk),
        )
        .route(
            "/api/masterdata/course-nominations/bulk-update",
            post(courses::update_nominations_bulk),
        )
        .route(
            "/api/masterdata/course-nominations",
            get(courses::list_nominations).post(courses::nominate),
        )
        .route(
            "/api/masterdata/course-nominations/{id}",
            put(courses::update_nomination).delete(courses::remove_nomination),
        )
        .route("/api/masterdata/course-planning/{course}", get(courses::planning))
        .route("/api/masterdata/course-needs", get(courses::needs))
        .with_state(auth.clone())
        .merge(person_fields::routes(auth.clone()))
        .merge(person_devices::routes(auth))
}

/// Nest: organization structure is visible to every authenticated user.
async fn departments(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let _user = require_user(&auth, &jar, &headers).await?;
    let rows = sqlx::query(
        r#"select id, name, short_name, type, parent_id, special_tasks, commander_id, deputy_ids,
                  statistics_relevant, population, version
           from masterdata.department order by name"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows.iter().map(department_json).collect();
    Ok(Json(json!(items)))
}

/// `Department` DTO of a row with the columns of `organization::DEPARTMENT_SELECT`.
pub(crate) fn department_json(r: &sqlx::postgres::PgRow) -> Value {
    let dept_type: String = r.get("type");
    let stats: Option<bool> = r.get("statistics_relevant");
    let statistics_relevant = stats.unwrap_or_else(|| STATISTICS_RELEVANT_TYPES.contains(&dept_type.as_str()));
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "name": r.get::<String, _>("name"),
        "shortName": r.get::<String, _>("short_name"),
        "type": dept_type,
        "parentId": opt_uuid(r, "parent_id"),
        "specialTasks": r.get::<Value, _>("special_tasks"),
        "commanderId": opt_uuid(r, "commander_id"),
        "deputyIds": r.get::<Value, _>("deputy_ids"),
        "statisticsRelevant": statistics_relevant,
        "population": r.get::<Option<i32>, _>("population"),
        "version": r.get::<i32, _>("version"),
    })
}

/// Nest: stations (incl. addresses) for every authenticated user.
async fn stations(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let _user = require_user(&auth, &jar, &headers).await?;
    let rows = sqlx::query(
        r#"select id, name, department_id, street, postal_code, city, permanently_staffed, notes, version
           from masterdata.station order by name"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows.iter().map(station_json).collect();
    Ok(Json(json!(items)))
}

/// `Station` DTO of a row with the columns of `organization::STATION_SELECT`.
pub(crate) fn station_json(r: &sqlx::postgres::PgRow) -> Value {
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
}

/// Nest: vehicles for every authenticated user.
async fn vehicles(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let _user = require_user(&auth, &jar, &headers).await?;
    // Nest `OrganizationController.vehicles`: optional department; retired vehicles only with `includeRetired=true`.
    let department = q.get("departmentId").filter(|d| !d.is_empty()).cloned();
    let include_retired = q.get("includeRetired").is_some_and(|v| v == "true");
    let rows = sqlx::query(
        r#"select id, designation, radio_call_sign, license_plate, vehicle_type, department_id, station_id,
                  seats, year_built, commissioned_on, decommissioned_on, cost_recovery_category,
                  statistics_category, status, notes, version
           from masterdata.vehicle
           where ($1::text is null or department_id::text = $1)
             and ($2 or status <> 'retired')
           order by designation"#,
    )
    .bind(department)
    .bind(include_retired)
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows.iter().map(vehicle_json).collect();
    Ok(Json(json!(items)))
}

/// `Vehicle` DTO of a row with the columns of `organization::VEHICLE_SELECT`.
pub(crate) fn vehicle_json(r: &sqlx::postgres::PgRow) -> Value {
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "designation": r.get::<String, _>("designation"),
        "radioCallSign": r.get::<String, _>("radio_call_sign"),
        "licensePlate": r.get::<String, _>("license_plate"),
        "vehicleType": r.get::<String, _>("vehicle_type"),
        "departmentId": r.get::<Uuid, _>("department_id").to_string(),
        "stationId": opt_uuid(r, "station_id"),
        "seats": r.get::<i32, _>("seats"),
        "yearBuilt": r.get::<Option<i32>, _>("year_built"),
        "commissionedOn": opt_date(r, "commissioned_on"),
        "decommissionedOn": opt_date(r, "decommissioned_on"),
        "costRecoveryCategory": r.get::<Option<String>, _>("cost_recovery_category"),
        "statisticsCategory": r.get::<String, _>("statistics_category"),
        "status": r.get::<String, _>("status"),
        "notes": r.get::<String, _>("notes"),
        "version": r.get::<i32, _>("version"),
    })
}

/// Nest: catalogs readable by every authenticated user (selection lists).
async fn catalog(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let _user = require_user(&auth, &jar, &headers).await?;
    let kind = q.get("kind").filter(|k| !k.is_empty()).cloned();
    let rows = sqlx::query(
        r#"select id, kind, key, name, sort_order, active, attributes, version
           from masterdata.catalog_entry
           where ($1::text is null or kind = $1)
           order by kind, sort_order, key"#,
    )
    .bind(kind)
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows.iter().map(catalog_json).collect();
    Ok(Json(json!(items)))
}

/// `CatalogEntry` DTO of a row with the columns `id, kind, key, name, sort_order, active, attributes, version`.
pub(crate) fn catalog_json(r: &sqlx::postgres::PgRow) -> Value {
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
}

/// Nest `GET /masterdata/persons`: session required; `READ` ∪ `DIRECTORY` + Art. 18; directory-only → redacted.
async fn persons(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::extract::Query(filter): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let has_read = scope.grant(PERSONS_READ).is_some();
    let has_directory = scope.grant(DIRECTORY).is_some();
    if !has_read && !has_directory {
        return Ok(Json(json!([])));
    }

    let brigade_visible = matches!(scope.grant(PERSONS_READ), Some(Grant::Brigade))
        || matches!(scope.grant(DIRECTORY), Some(Grant::Brigade));
    let mut visible_depts: Vec<Uuid> = Vec::new();
    if !brigade_visible {
        for perm in [PERSONS_READ, DIRECTORY] {
            if let Some(ids) = scope.covered_departments(perm) {
                for id in ids {
                    if let Ok(u) = Uuid::parse_str(&id) {
                        if !visible_depts.contains(&u) {
                            visible_depts.push(u);
                        }
                    }
                }
            }
        }
        if visible_depts.is_empty() {
            return Ok(Json(json!([])));
        }
    }

    // $1 visible departments (null = brigade-wide), $2 status, $3 include left, $4 department,
    // $5 qualification, $6 departments with the personnel file (null = brigade-wide), $7.. search words.
    let visibility_sql = " and ($1::uuid[] is null or exists (
              select 1 from masterdata.membership m_vis
              where m_vis.person_id = p.id
                and m_vis.department_id = any($1::uuid[])
                and m_vis.\"from\" <= current_date
                and (m_vis.\"to\" is null or m_vis.\"to\" >= current_date)
            ))";
    let visible_bind: Option<Vec<Uuid>> = if brigade_visible { None } else { Some(visible_depts.clone()) };
    let status = filter.get("status").filter(|v| !v.is_empty()).cloned();
    let include_left = filter.get("includeLeft").map(|v| v == "true").unwrap_or(false);
    let department: Option<Uuid> = match filter.get("departmentId").filter(|v| !v.is_empty()) {
        Some(v) => match Uuid::parse_str(v) {
            Ok(u) => Some(u),
            Err(_) => return Ok(Json(json!([]))),
        },
        None => None,
    };
    let qualification = filter.get("qualification").filter(|v| !v.is_empty()).cloned();
    // Qualifications belong to the personnel file: filtering by them stays within the readable scope.
    if qualification.is_some() && !has_read {
        return Ok(Json(json!([])));
    }
    let (visible_bind, visibility_sql) = if qualification.is_some() && has_read {
        let read_all = matches!(scope.grant(PERSONS_READ), Some(Grant::Brigade));
        if read_all {
            (None, visibility_sql)
        } else {
            let mut ids: Vec<Uuid> = Vec::new();
            for id in scope.covered_departments(PERSONS_READ).unwrap_or_default() {
                if let Ok(u) = Uuid::parse_str(&id) {
                    ids.push(u);
                }
            }
            (Some(ids), visibility_sql)
        }
    } else {
        (visible_bind, visibility_sql)
    };
    let read_bind: Option<Vec<Uuid>> = if matches!(scope.grant(PERSONS_READ), Some(Grant::Brigade)) {
        None
    } else {
        let mut ids: Vec<Uuid> = Vec::new();
        for id in scope.covered_departments(PERSONS_READ).unwrap_or_default() {
            if let Ok(u) = Uuid::parse_str(&id) {
                ids.push(u);
            }
        }
        Some(ids)
    };
    let personnel_expr = if has_read {
        "(case when $6::uuid[] is null or exists (select 1 from masterdata.membership m_pn where m_pn.person_id = p.id and m_pn.department_id = any($6::uuid[]) and m_pn.\"from\" <= current_date and (m_pn.\"to\" is null or m_pn.\"to\" >= current_date)) then p.personnel_number end)"
    } else {
        "null::text"
    };
    let words = forga_core::data_api::words_where_sql(
        filter.get("q").map(String::as_str).unwrap_or(""),
        &["p.first_name", "p.last_name", personnel_expr],
        7,
    );
    let words_sql = words.as_ref().map(|w| format!(" and {}", w.sql)).unwrap_or_default();

    // Nest `notRestricted` / ProcessingRestrictions.active — skip Art. 18 while privacy inactive.
    let not_restricted = forga_core::privacy::not_restricted_sql(&auth.db.pool, "p.id::text").await;
    // Berlin day, as Nest `today()` (the date of the server database may differ).
    let today = forga_core::validate::berlin_today();
    let sql = format!(
        r#"select p.id, p.personnel_number, p.first_name, p.last_name, p.status, p.phone_mobile, p.email,
                  (select m.department_id from masterdata.membership m
                     where m.person_id = p.id and m."from" <= '{today}'::date and (m."to" is null or m."to" >= '{today}'::date)
                     order by m."primary" desc, m."from" limit 1) as primary_department_id,
                  coalesce((select jsonb_agg(d.department_id::text order by d.first_from)
                     from (select m.department_id, min(m."from") as first_from
                             from masterdata.membership m
                            where m.person_id = p.id
                              and ((m."from" <= '{today}'::date and (m."to" is null or m."to" >= '{today}'::date))
                                   or (p.status = 'left' and not exists (
                                        select 1 from masterdata.membership a where a.person_id = p.id
                                           and a."from" <= '{today}'::date and (a."to" is null or a."to" >= '{today}'::date))))
                            group by m.department_id) d), '[]'::jsonb) as department_ids,
                  (select r.rank from masterdata.rank_assignment r
                     where r.person_id = p.id and r.since <= '{today}'::date
                     order by r.since desc, r.id asc limit 1) as rank,
                  coalesce((select jsonb_agg(q.qualification order by q.qualification)
                     from (select distinct q0.qualification from masterdata.person_qualification q0
                            where q0.person_id = p.id and q0.acquired_on <= '{today}'::date
                              and (q0.valid_until is null or q0.valid_until >= '{today}'::date)) q), '[]'::jsonb) as qualifications
           from masterdata.person p
           where (($2::text is not null and p.status = $2) or ($2::text is null and ($3::bool or p.status <> 'left')))
             and ($4::uuid is null or exists (select 1 from masterdata.membership m_d where m_d.person_id = p.id and m_d.department_id = $4))
             and ($5::text is null or exists (select 1 from masterdata.person_qualification q_f where q_f.person_id = p.id and q_f.qualification = $5))
             {not_restricted}
             {visibility_sql}
             {words_sql}
           order by p.last_name, p.first_name, p.id"#
    );

    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(visible_bind)
        .bind(status)
        .bind(include_left)
        .bind(department)
        .bind(qualification)
        .bind(read_bind);
    if let Some(w) = &words {
        for like in &w.likes {
            query = query.bind(like);
        }
    }
    let rows = query.fetch_all(&auth.db.pool).await?;

    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let depts_val: Value = r.get("department_ids");
            let depts: Vec<String> = depts_val
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            let can_read = matches!(scope.grant(PERSONS_READ), Some(Grant::Brigade))
                || depts.iter().any(|d| scope.can_in(PERSONS_READ, d));
            if can_read {
                json!({
                    "id": r.get::<Uuid, _>("id").to_string(),
                    "personnelNumber": r.get::<Option<String>, _>("personnel_number"),
                    "firstName": r.get::<String, _>("first_name"),
                    "lastName": r.get::<String, _>("last_name"),
                    "status": r.get::<String, _>("status"),
                    "rank": r.get::<Option<String>, _>("rank"),
                    "primaryDepartmentId": opt_uuid(&r, "primary_department_id"),
                    "departmentIds": depts,
                    "qualifications": r.get::<Value, _>("qualifications"),
                    "phoneMobile": r.get::<String, _>("phone_mobile"),
                    "email": r.get::<String, _>("email"),
                })
            } else {
                // Nest `restrictedSummary`: directory-only, no personnel file fields.
                json!({
                    "id": r.get::<Uuid, _>("id").to_string(),
                    "personnelNumber": Value::Null,
                    "firstName": r.get::<String, _>("first_name"),
                    "lastName": r.get::<String, _>("last_name"),
                    "status": r.get::<String, _>("status"),
                    "rank": Value::Null,
                    "primaryDepartmentId": opt_uuid(&r, "primary_department_id"),
                    "departmentIds": depts,
                    "qualifications": json!([]),
                    "phoneMobile": "",
                    "email": "",
                    "restricted": true,
                })
            }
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
