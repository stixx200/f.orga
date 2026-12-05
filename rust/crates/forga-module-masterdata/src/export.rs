//! Nest `MasterdataData.exportAll` / `exportPerson` → `ExportRegistry`.

use forga_core::data_api::{self, dump_by_person, dump_table, dump_where, nest_row};
use forga_core::error::ApiResult;
use serde_json::{json, Value};

const PERSON: &[(&str, &str)] = &[("personId", "person")];
const PERSON_DEPT: &[(&str, &str)] = &[("personId", "person"), ("departmentId", "department")];
const CHECK: &[(&str, &str)] = &[
    ("personId", "person"),
    ("checkedById", "checkedBy"),
];
const GROUP: &[(&str, &str)] = &[("departmentId", "department"), ("leaderId", "leader")];
const COURSE_ATT: &[(&str, &str)] = &[
    ("personId", "person"),
    ("courseId", "course"),
    ("runId", "run"),
];
const COURSE_NOM: &[(&str, &str)] = &[
    ("personId", "person"),
    ("courseId", "course"),
    ("runId", "run"),
];
const COURSE_RUN: &[(&str, &str)] = &[("courseId", "course")];
const STATION: &[(&str, &str)] = &[("departmentId", "department")];
const VEHICLE: &[(&str, &str)] = &[
    ("departmentId", "department"),
    ("stationId", "station"),
];
const DEPARTMENT: &[(&str, &str)] = &[("parentId", "parent"), ("commanderId", "commander")];

/// Nest `ExportRegistry.register('masterdata', …)`.
pub fn register_export() {
    data_api::register_export_with_person(
        "masterdata",
        |auth, _user| async move { export_all(&auth).await },
        |auth, person_id| async move { export_person(&auth, &person_id).await },
    );
}

async fn export_all(auth: &forga_core::auth::AuthState) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    Ok(json!({
        "catalog": dump_table(pool, "masterdata.catalog_entry", &[], &[]).await?,
        "departments": dump_table(pool, "masterdata.department", DEPARTMENT, &[]).await?,
        "stations": dump_table(pool, "masterdata.station", STATION, &[]).await?,
        "vehicles": dump_table(pool, "masterdata.vehicle", VEHICLE, &[]).await?,
        "persons": dump_table(pool, "masterdata.person", &[], &[]).await?,
        "memberships": dump_table(pool, "masterdata.membership", PERSON_DEPT, &[]).await?,
        "qualifications": dump_table(pool, "masterdata.person_qualification", PERSON, &[]).await?,
        "ranks": dump_table(pool, "masterdata.rank_assignment", PERSON, &[]).await?,
        "honors": dump_table(pool, "masterdata.honor_award", PERSON, &[]).await?,
        "offices": dump_table(pool, "masterdata.office_assignment", PERSON, &[]).await?,
        "restPeriods": dump_table(pool, "masterdata.rest_period", PERSON, &[]).await?,
        "driverLicenseChecks": dump_table(pool, "masterdata.driver_license_check", CHECK, &[]).await?,
        "driverLicenseRequests": dump_table(pool, "masterdata.driver_license_request", PERSON, &[]).await?,
        "driverLicenseTokens": dump_table(pool, "masterdata.driver_license_token", PERSON, &["codeHash"]).await?,
        "personDeviceTokens": dump_table(pool, "masterdata.person_device_token", PERSON, &["codeHash"]).await?,
        "groups": dump_table(pool, "masterdata.department_group", GROUP, &[]).await?,
        "courses": dump_table(pool, "masterdata.course", &[], &[]).await?,
        "courseRuns": dump_table(pool, "masterdata.course_run", COURSE_RUN, &[]).await?,
        "courseAttendances": dump_table(pool, "masterdata.course_attendance", COURSE_ATT, &[]).await?,
        "courseNominations": dump_table(pool, "masterdata.course_nomination", COURSE_NOM, &[]).await?,
    }))
}

async fn export_person(auth: &forga_core::auth::AuthState, person_id: &str) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let person_rows = dump_where(
        pool,
        "masterdata.person",
        "t.id::text = $1",
        person_id,
        &[],
        &[],
    )
    .await?;
    let Some(person) = person_rows.into_iter().next() else {
        return Ok(json!({}));
    };
    let groups = sqlx::query_scalar::<_, Value>(
        r#"select to_jsonb(t) from masterdata.department_group t
           where t.leader_id::text = $1
              or exists (
                   select 1 from jsonb_array_elements_text(coalesce(t.member_ids, '[]'::jsonb)) m
                   where m = $1
                 )"#,
    )
    .bind(person_id)
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default)
    .into_iter()
    .map(|r| nest_row(r, GROUP, &[]))
    .collect::<Vec<_>>();

    let history = dump_where(
        pool,
        "core.history",
        "(t.entity = 'masterdata.person' and t.entity_id = $1)
          or (t.parent_entity = 'masterdata.person' and t.parent_id = $1)",
        person_id,
        &[],
        &[],
    )
    .await
    .unwrap_or_else(forga_core::error::log_default);

    Ok(json!({
        "person": person,
        "memberships": dump_by_person(pool, "masterdata.membership", person_id, PERSON_DEPT, &[]).await?,
        "qualifications": dump_by_person(pool, "masterdata.person_qualification", person_id, PERSON, &[]).await?,
        "ranks": dump_by_person(pool, "masterdata.rank_assignment", person_id, PERSON, &[]).await?,
        "honors": dump_by_person(pool, "masterdata.honor_award", person_id, PERSON, &[]).await?,
        "offices": dump_by_person(pool, "masterdata.office_assignment", person_id, PERSON, &[]).await?,
        "restPeriods": dump_by_person(pool, "masterdata.rest_period", person_id, PERSON, &[]).await?,
        "driverLicenseChecks": dump_by_person(pool, "masterdata.driver_license_check", person_id, CHECK, &[]).await?,
        "driverLicenseRequests": dump_by_person(pool, "masterdata.driver_license_request", person_id, PERSON, &[]).await?,
        "driverLicenseTokens": dump_by_person(pool, "masterdata.driver_license_token", person_id, PERSON, &["codeHash"]).await?,
        "personDeviceTokens": dump_by_person(pool, "masterdata.person_device_token", person_id, PERSON, &["codeHash"]).await?,
        "groups": groups,
        "courseAttendances": dump_by_person(pool, "masterdata.course_attendance", person_id, COURSE_ATT, &[]).await?,
        "courseNominations": dump_by_person(pool, "masterdata.course_nomination", person_id, COURSE_NOM, &[]).await?,
        "history": history,
    }))
}
