//! Person career / status lifecycle (Nest `PersonsController` sub-routes).
//!
//! Qualifications, ranks, offices, honors, rest periods, probation, admission, status, transfers,
//! leave, honor certificates (count + PDF), and `GET /api/masterdata/persons/{id}`.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::Json;
use axum_extra::extract::CookieJar;
use forga_core::access_log;
use forga_core::auth::AuthState;
use forga_core::documents::{self, Certificate, CertificatesOptions, PDF_CONTENT_TYPE};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::events::{self, names, EventContext};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{
    load_fields, record_created, record_deleted, record_updated, HistoryActor, HistoryParent,
};
use forga_core::validate::berlin_today;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::common::{
    bad_request, conflict, membership_rules, not_found, table_exists, Scope, PERSONS_READ, PERSONS_SENSITIVE,
    PERSONS_WRITE,
};
use crate::form::open;
use crate::persons_write::{
    add_days, add_months, age_on, append_note, assert_not_before_birth, can_person, day, denied, load_person,
    person_dto, probation_end, PersonState,
};

const PERSON_TABLE: &str = "masterdata.person";
const QUALIFICATION_TABLE: &str = "masterdata.person_qualification";
const RANK_TABLE: &str = "masterdata.rank_assignment";
const HONOR_TABLE: &str = "masterdata.honor_award";
const OFFICE_TABLE: &str = "masterdata.office_assignment";
const REST_TABLE: &str = "masterdata.rest_period";
const MEMBERSHIP_TABLE: &str = "masterdata.membership";
const GROUP_TABLE: &str = "masterdata.department_group";
const DEPARTMENT_TABLE: &str = "masterdata.department";
/// Nest `PERSON_SENSITIVE_AREA` — read log when sensitive person fields are visible.
const PERSON_SENSITIVE_AREA: &str = "masterdata.person-sensitive";
const QUALIFICATION_RENAMES: &[(&str, &str)] = &[("personId", "person"), ("courseAttendanceId", "courseAttendance")];
const RANK_RENAMES: &[(&str, &str)] = &[("personId", "person")];
const HONOR_RENAMES: &[(&str, &str)] = &[("personId", "person")];
const OFFICE_RENAMES: &[(&str, &str)] = &[("personId", "person"), ("departmentId", "department")];
const REST_RENAMES: &[(&str, &str)] = &[("personId", "person")];
const MEMBERSHIP_RENAMES: &[(&str, &str)] = &[("personId", "person"), ("departmentId", "department")];
const GROUP_RENAMES: &[(&str, &str)] = &[("departmentId", "department"), ("leaderId", "leader")];

fn person_parent(person: Uuid) -> HistoryParent {
    HistoryParent::new(PERSON_TABLE, person)
}

async fn require_catalog(conn: &mut PgConnection, kind: &str, key: &str) -> ApiResult<()> {
    let ok: bool = sqlx::query_scalar(
        r#"select exists(select 1 from masterdata.catalog_entry where kind = $1 and key = $2 and active)"#,
    )
    .bind(kind)
    .bind(key)
    .fetch_one(conn)
    .await?;
    if ok {
        Ok(())
    } else {
        Err(bad_request("catalog.unknownKey", json!({ "kind": kind, "key": key })))
    }
}

async fn catalog_validity_months(conn: &mut PgConnection, key: &str) -> ApiResult<Option<i32>> {
    let attrs: Option<Value> = sqlx::query_scalar(
        r#"select attributes from masterdata.catalog_entry where kind = 'qualification' and key = $1"#,
    )
    .bind(key)
    .fetch_optional(conn)
    .await?;
    Ok(attrs
        .as_ref()
        .and_then(|a| a.get("validityMonths"))
        .and_then(Value::as_i64)
        .map(|n| n as i32))
}

async fn load_sensitive(
    auth: &AuthState,
    scope: &Scope<'_>,
    user: &forga_core::auth::AuthedUser,
    conn: &mut PgConnection,
    id: Uuid,
) -> ApiResult<PersonState> {
    let person = load_person(auth, scope, user, conn, id, PERSONS_WRITE).await?;
    if !can_person(scope, PERSONS_SENSITIVE, &person) {
        return Err(denied(auth, user, PERSONS_SENSITIVE).await);
    }
    Ok(person)
}

async fn assert_nothing_held(pool: &sqlx::PgPool, person_id: Uuid) -> ApiResult<()> {
    let mut modules = Vec::new();
    let mut count = 0i64;
    if table_exists(pool, "clothing.item").await {
        let n: i64 = sqlx::query_scalar(
            r#"select count(*) from clothing.item where holder_id = $1 and status = 'issued'"#,
        )
        .bind(person_id.to_string())
        .fetch_one(pool)
        .await
        .unwrap_or(0);
        if n > 0 {
            modules.push("clothing");
            count += n;
        }
    }
    if count > 0 {
        return Err(conflict(
            "masterdata.personHoldsItems",
            json!({ "modules": modules, "count": count }),
        ));
    }
    Ok(())
}

/// `GET /api/masterdata/persons/{id}`
pub async fn get_person(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PERSONS_READ).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let _person = load_person(&auth, &scope, &user, &mut conn, id, PERSONS_READ).await?;
    if can_person(&scope, PERSONS_SENSITIVE, &_person) {
        let person_id = id.to_string();
        // Nest `AccessLog.record`: skips own person; under impersonation logs the administrator.
        access_log::record(
            &auth.db.pool,
            &user,
            &[Some(person_id.as_str())],
            PERSON_SENSITIVE_AREA,
        )
        .await;
    }
    Ok(Json(person_dto(&auth, &scope, &user, &mut conn, id).await?))
}

/// `POST /api/masterdata/persons/{id}/qualifications`
pub async fn add_qualification(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let qualification = f.string_raw("qualification");
    let acquired_on = f.date("acquiredOn");
    let valid_until = f.opt_date("validUntil");
    let notes = f.text("notes", "");
    f.done()?;
    let acquired_on = acquired_on.expect("validated");
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    require_catalog(&mut tx, "qualification", &qualification).await?;
    assert_not_before_birth(person.birth_date.as_deref(), &[Some(acquired_on.as_str())])?;
    let months = catalog_validity_months(&mut tx, &qualification).await?;
    let until = valid_until.or_else(|| months.and_then(|m| add_months(&acquired_on, m)));
    let entry_id = Uuid::now_v7();
    let actor = HistoryActor::from(&user);
    sqlx::query(
        r#"insert into masterdata.person_qualification
           (id, person_id, qualification, acquired_on, valid_until, course_attendance_id, notes)
           values ($1, $2, $3, $4, $5, null, $6)"#,
    )
    .bind(entry_id)
    .bind(id)
    .bind(&qualification)
    .bind(day(&acquired_on))
    .bind(until.as_deref().and_then(day))
    .bind(&notes)
    .execute(&mut *tx)
    .await?;
    record_created(&mut tx, &actor, QUALIFICATION_TABLE, entry_id, Some(person_parent(id)), QUALIFICATION_RENAMES)
        .await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    events::publish(
        &EventContext::from(&auth),
        names::MASTERDATA_QUALIFICATION_CHANGED,
        json!({ "personId": id.to_string(), "qualification": qualification }),
    )
    .await;
    Ok(Json(dto))
}

/// `DELETE /api/masterdata/persons/{id}/qualifications/{entryId}`
pub async fn remove_qualification(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, entry_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let _person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    let qualification: Option<String> = sqlx::query_scalar(
        r#"select qualification from masterdata.person_qualification where id = $1 and person_id = $2"#,
    )
    .bind(entry_id)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(qualification) = qualification else {
        return Err(not_found());
    };
    let actor = HistoryActor::from(&user);
    record_deleted(&mut tx, &actor, QUALIFICATION_TABLE, entry_id, Some(person_parent(id))).await?;
    sqlx::query(r#"delete from masterdata.person_qualification where id = $1"#)
        .bind(entry_id)
        .execute(&mut *tx)
        .await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    events::publish(
        &EventContext::from(&auth),
        names::MASTERDATA_QUALIFICATION_CHANGED,
        json!({ "personId": id.to_string(), "qualification": qualification }),
    )
    .await;
    Ok(Json(dto))
}

/// `POST /api/masterdata/persons/{id}/ranks`
pub async fn add_rank(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    scope.require_brigade(PERSONS_WRITE)?;
    let mut f = open(&body)?;
    let rank = f.string_raw("rank");
    let since = f.date("since");
    let notes = f.text("notes", "");
    f.done()?;
    let since = since.expect("validated");
    let mut tx = auth.db.pool.begin().await?;
    let person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    require_catalog(&mut tx, "rank", &rank).await?;
    assert_not_before_birth(person.birth_date.as_deref(), &[Some(since.as_str())])?;
    let entry_id = Uuid::now_v7();
    let actor = HistoryActor::from(&user);
    sqlx::query(
        r#"insert into masterdata.rank_assignment (id, person_id, rank, since, notes)
           values ($1, $2, $3, $4, $5)"#,
    )
    .bind(entry_id)
    .bind(id)
    .bind(&rank)
    .bind(day(&since))
    .bind(&notes)
    .execute(&mut *tx)
    .await?;
    record_created(&mut tx, &actor, RANK_TABLE, entry_id, Some(person_parent(id)), RANK_RENAMES).await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `DELETE /api/masterdata/persons/{id}/ranks/{entryId}`
pub async fn remove_rank(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, entry_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    scope.require_brigade(PERSONS_WRITE)?;
    let mut tx = auth.db.pool.begin().await?;
    let _person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    let exists: bool = sqlx::query_scalar(
        r#"select exists(select 1 from masterdata.rank_assignment where id = $1 and person_id = $2)"#,
    )
    .bind(entry_id)
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if !exists {
        return Err(not_found());
    }
    let actor = HistoryActor::from(&user);
    record_deleted(&mut tx, &actor, RANK_TABLE, entry_id, Some(person_parent(id))).await?;
    sqlx::query(r#"delete from masterdata.rank_assignment where id = $1 and person_id = $2"#)
        .bind(entry_id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `POST /api/masterdata/persons/{id}/offices`
pub async fn add_office(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let office = f.string_raw("office");
    let department_id = f.opt_uuid("departmentId");
    let from = f.date("from");
    let to = f.opt_date("to");
    let notes = f.text("notes", "");
    f.done()?;
    let from = from.expect("validated");
    if to.as_deref().is_some_and(|t| t < from.as_str()) {
        return Err(bad_request("validation.failed", json!({})));
    }
    let scope = Scope::load(&auth.db.pool, &user).await?;
    match department_id {
        Some(dept) => scope.require_in(PERSONS_WRITE, &dept.to_string())?,
        None => scope.require_brigade(PERSONS_WRITE)?,
    }
    let mut tx = auth.db.pool.begin().await?;
    let person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    require_catalog(&mut tx, "office", &office).await?;
    if let Some(dept) = department_id {
        let exists: bool = sqlx::query_scalar(r#"select exists(select 1 from masterdata.department where id = $1)"#)
            .bind(dept)
            .fetch_one(&mut *tx)
            .await?;
        if !exists {
            return Err(bad_request("masterdata.unknownDepartment", json!({})));
        }
    }
    assert_not_before_birth(person.birth_date.as_deref(), &[Some(from.as_str())])?;
    let entry_id = Uuid::now_v7();
    let actor = HistoryActor::from(&user);
    sqlx::query(
        r#"insert into masterdata.office_assignment (id, person_id, office, department_id, "from", "to", notes)
           values ($1, $2, $3, $4, $5, $6, $7)"#,
    )
    .bind(entry_id)
    .bind(id)
    .bind(&office)
    .bind(department_id.map(|d| d.to_string()))
    .bind(day(&from))
    .bind(to.as_deref().and_then(day))
    .bind(&notes)
    .execute(&mut *tx)
    .await?;
    record_created(&mut tx, &actor, OFFICE_TABLE, entry_id, Some(person_parent(id)), OFFICE_RENAMES).await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `PUT /api/masterdata/persons/{id}/offices/{entryId}`
pub async fn update_office(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, entry_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let office = f.string_raw("office");
    let department_id = f.opt_uuid("departmentId");
    let from = f.date("from");
    let to = f.opt_date("to");
    let notes = f.text("notes", "");
    if let (Some(f_), Some(t_)) = (from.as_deref(), to.as_deref()) {
        if t_ < f_ {
            f.fail("to", "custom", "End before start");
        }
    }
    f.done()?;
    let from = from.expect("validated");
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    let existing = sqlx::query(
        r#"select department_id from masterdata.office_assignment where id = $1 and person_id = $2"#,
    )
    .bind(entry_id)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(not_found)?;
    let existing_dept: Option<String> = existing.get("department_id");
    match existing_dept.as_deref() {
        Some(dept) => scope.require_in(PERSONS_WRITE, dept)?,
        None => scope.require_brigade(PERSONS_WRITE)?,
    }
    match department_id {
        Some(dept) => scope.require_in(PERSONS_WRITE, &dept.to_string())?,
        None => scope.require_brigade(PERSONS_WRITE)?,
    }
    require_catalog(&mut tx, "office", &office).await?;
    if let Some(dept) = department_id {
        let exists: bool = sqlx::query_scalar(r#"select exists(select 1 from masterdata.department where id = $1)"#)
            .bind(dept)
            .fetch_one(&mut *tx)
            .await?;
        if !exists {
            return Err(bad_request("masterdata.unknownDepartment", json!({})));
        }
    }
    assert_not_before_birth(person.birth_date.as_deref(), &[Some(from.as_str())])?;
    let actor = HistoryActor::from(&user);
    let before = load_fields(&mut tx, OFFICE_TABLE, entry_id, OFFICE_RENAMES, &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update masterdata.office_assignment
           set office = $3, department_id = $4, "from" = $5, "to" = $6, notes = $7
           where id = $1 and person_id = $2"#,
    )
    .bind(entry_id)
    .bind(id)
    .bind(&office)
    .bind(department_id.map(|d| d.to_string()))
    .bind(day(&from))
    .bind(to.as_deref().and_then(day))
    .bind(&notes)
    .execute(&mut *tx)
    .await?;
    record_updated(&mut tx, &actor, OFFICE_TABLE, entry_id, Some(person_parent(id)), &before, OFFICE_RENAMES).await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `DELETE /api/masterdata/persons/{id}/offices/{entryId}`
pub async fn remove_office(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, entry_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let _person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    let existing = sqlx::query(
        r#"select department_id from masterdata.office_assignment where id = $1 and person_id = $2"#,
    )
    .bind(entry_id)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(not_found)?;
    let existing_dept: Option<String> = existing.get("department_id");
    match existing_dept.as_deref() {
        Some(dept) => scope.require_in(PERSONS_WRITE, dept)?,
        None => scope.require_brigade(PERSONS_WRITE)?,
    }
    let actor = HistoryActor::from(&user);
    record_deleted(&mut tx, &actor, OFFICE_TABLE, entry_id, Some(person_parent(id))).await?;
    sqlx::query(r#"delete from masterdata.office_assignment where id = $1"#)
        .bind(entry_id)
        .execute(&mut *tx)
        .await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `POST /api/masterdata/persons/{id}/rest-periods`
pub async fn add_rest_period(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let reason = f.choice("reason", &["dormant", "other-brigade"], None);
    let from = f.date("from");
    let to = f.opt_date("to");
    let notes = f.text("notes", "");
    f.done()?;
    let from = from.expect("validated");
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let _person = load_sensitive(&auth, &scope, &user, &mut tx, id).await?;
    let entry_id = Uuid::now_v7();
    let actor = HistoryActor::from(&user);
    sqlx::query(
        r#"insert into masterdata.rest_period (id, person_id, reason, "from", "to", notes)
           values ($1, $2, $3, $4, $5, $6)"#,
    )
    .bind(entry_id)
    .bind(id)
    .bind(&reason)
    .bind(day(&from))
    .bind(to.as_deref().and_then(day))
    .bind(&notes)
    .execute(&mut *tx)
    .await?;
    record_created(&mut tx, &actor, REST_TABLE, entry_id, Some(person_parent(id)), REST_RENAMES).await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `PUT /api/masterdata/persons/{id}/rest-periods/{entryId}`
pub async fn update_rest_period(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, entry_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let reason = f.choice("reason", &["dormant", "other-brigade"], None);
    let from = f.date("from");
    let to = f.opt_date("to");
    let notes = f.text("notes", "");
    f.done()?;
    let from = from.expect("validated");
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let _person = load_sensitive(&auth, &scope, &user, &mut tx, id).await?;
    let exists: bool = sqlx::query_scalar(
        r#"select exists(select 1 from masterdata.rest_period where id = $1 and person_id = $2)"#,
    )
    .bind(entry_id)
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if !exists {
        return Err(not_found());
    }
    let actor = HistoryActor::from(&user);
    let before = load_fields(&mut tx, REST_TABLE, entry_id, REST_RENAMES, &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update masterdata.rest_period
           set reason = $3, "from" = $4, "to" = $5, notes = $6
           where id = $1 and person_id = $2"#,
    )
    .bind(entry_id)
    .bind(id)
    .bind(&reason)
    .bind(day(&from))
    .bind(to.as_deref().and_then(day))
    .bind(&notes)
    .execute(&mut *tx)
    .await?;
    record_updated(&mut tx, &actor, REST_TABLE, entry_id, Some(person_parent(id)), &before, REST_RENAMES).await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `DELETE /api/masterdata/persons/{id}/rest-periods/{entryId}`
pub async fn remove_rest_period(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, entry_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let _person = load_sensitive(&auth, &scope, &user, &mut tx, id).await?;
    let exists: bool = sqlx::query_scalar(
        r#"select exists(select 1 from masterdata.rest_period where id = $1 and person_id = $2)"#,
    )
    .bind(entry_id)
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if !exists {
        return Err(not_found());
    }
    let actor = HistoryActor::from(&user);
    record_deleted(&mut tx, &actor, REST_TABLE, entry_id, Some(person_parent(id))).await?;
    sqlx::query(r#"delete from masterdata.rest_period where id = $1 and person_id = $2"#)
        .bind(entry_id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `POST /api/masterdata/persons/{id}/honors`
pub async fn add_honor(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let honor = f.string_raw("honor");
    let awarded_on = f.date("awardedOn");
    let notes = f.text("notes", "");
    f.done()?;
    let awarded_on = awarded_on.expect("validated");
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    require_catalog(&mut tx, "honor", &honor).await?;
    assert_not_before_birth(person.birth_date.as_deref(), &[Some(awarded_on.as_str())])?;
    let entry_id = Uuid::now_v7();
    let actor = HistoryActor::from(&user);
    sqlx::query(
        r#"insert into masterdata.honor_award (id, person_id, honor, awarded_on, notes)
           values ($1, $2, $3, $4, $5)"#,
    )
    .bind(entry_id)
    .bind(id)
    .bind(&honor)
    .bind(day(&awarded_on))
    .bind(&notes)
    .execute(&mut *tx)
    .await?;
    record_created(&mut tx, &actor, HONOR_TABLE, entry_id, Some(person_parent(id)), HONOR_RENAMES).await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `DELETE /api/masterdata/persons/{id}/honors/{entryId}`
pub async fn remove_honor(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, entry_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let _person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    let exists: bool = sqlx::query_scalar(
        r#"select exists(select 1 from masterdata.honor_award where id = $1 and person_id = $2)"#,
    )
    .bind(entry_id)
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if !exists {
        return Err(not_found());
    }
    let actor = HistoryActor::from(&user);
    record_deleted(&mut tx, &actor, HONOR_TABLE, entry_id, Some(person_parent(id))).await?;
    sqlx::query(r#"delete from masterdata.honor_award where id = $1 and person_id = $2"#)
        .bind(entry_id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

#[derive(Debug, Deserialize, Default)]
pub struct HonorCertQuery {
    pub from: Option<String>,
    pub to: Option<String>,
    pub honor: Option<String>,
    pub ids: Option<String>,
}

struct HonorAwardRow {
    first_name: String,
    last_name: String,
    honor: String,
    awarded_on: String,
}

fn german_date(iso: &str) -> String {
    let parts: Vec<&str> = iso.split('-').collect();
    match parts.as_slice() {
        [y, m, d] => format!("{d}.{m}.{y}"),
        _ => iso.to_string(),
    }
}

/// Nest `awards()`: honors of persons the user may read, filtered by period/honor or by IDs.
async fn visible_honor_awards(
    auth: &AuthState,
    scope: &Scope<'_>,
    user: &forga_core::auth::AuthedUser,
    query: &HonorCertQuery,
) -> ApiResult<Vec<HonorAwardRow>> {
    let year = berlin_today()[..4].to_string();
    let from = query.from.clone().unwrap_or_else(|| format!("{year}-01-01"));
    let to = query.to.clone().unwrap_or_else(|| format!("{year}-12-31"));
    let wanted: Option<Vec<Uuid>> = query.ids.as_deref().map(|ids| {
        ids.split(',').filter_map(|s| Uuid::parse_str(s.trim()).ok()).collect()
    });

    let rows = if let Some(ids) = &wanted {
        sqlx::query(
            r#"select h.id as award_id, h.person_id, p.first_name, p.last_name, h.honor, h.awarded_on::text as awarded_on
               from masterdata.honor_award h
               join masterdata.person p on p.id = h.person_id
               where h.id = any($1)"#,
        )
        .bind(ids)
        .fetch_all(&auth.db.pool)
        .await?
    } else if let Some(honor) = query.honor.as_deref() {
        sqlx::query(
            r#"select h.id as award_id, h.person_id, p.first_name, p.last_name, h.honor, h.awarded_on::text as awarded_on
               from masterdata.honor_award h
               join masterdata.person p on p.id = h.person_id
               where h.awarded_on::text >= $1 and h.awarded_on::text <= $2 and h.honor = $3"#,
        )
        .bind(&from)
        .bind(&to)
        .bind(honor)
        .fetch_all(&auth.db.pool)
        .await?
    } else {
        sqlx::query(
            r#"select h.id as award_id, h.person_id, p.first_name, p.last_name, h.honor, h.awarded_on::text as awarded_on
               from masterdata.honor_award h
               join masterdata.person p on p.id = h.person_id
               where h.awarded_on::text >= $1 and h.awarded_on::text <= $2"#,
        )
        .bind(&from)
        .bind(&to)
        .fetch_all(&auth.db.pool)
        .await?
    };

    let mut awards = Vec::new();
    for row in rows {
        let person_id: Uuid = row.get("person_id");
        let mut conn = auth.db.pool.acquire().await?;
        if load_person(auth, scope, user, &mut conn, person_id, PERSONS_READ)
            .await
            .is_err()
        {
            continue;
        }
        awards.push(HonorAwardRow {
            first_name: row.get("first_name"),
            last_name: row.get("last_name"),
            honor: row.get("honor"),
            awarded_on: row.get("awarded_on"),
        });
    }
    awards.sort_by(|a, b| {
        a.awarded_on
            .cmp(&b.awarded_on)
            .then_with(|| a.last_name.cmp(&b.last_name))
    });
    Ok(awards)
}

/// `GET /api/masterdata/persons/honors/certificates`
pub async fn honor_certificate_count(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<HonorCertQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PERSONS_READ).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let awards = visible_honor_awards(&auth, &scope, &user, &query).await?;
    Ok(Json(json!({ "count": awards.len() })))
}

/// `GET /api/masterdata/persons/honors/certificates.pdf`
pub async fn honor_certificates_pdf(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<HonorCertQuery>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PERSONS_READ).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let awards = visible_honor_awards(&auth, &scope, &user, &query).await?;
    if awards.is_empty() {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "masterdata.noHonors"));
    }

    let config: Value = sqlx::query_scalar(r#"select value from core.setting where section = 'masterdata.certificates'"#)
        .fetch_optional(&auth.db.pool)
        .await?
        .unwrap_or(json!({}));
    let honor_text = config
        .get("honorText")
        .and_then(Value::as_str)
        .unwrap_or("wird in Anerkennung der Verdienste um das Feuerwehrwesen ausgezeichnet mit\n{honor}");
    let place = config.get("place").and_then(Value::as_str).unwrap_or("").to_string();
    let signer = config.get("signer").and_then(Value::as_str).unwrap_or("").to_string();

    let brigade: Value = sqlx::query_scalar(r#"select value from core.setting where section = 'brigade'"#)
        .fetch_optional(&auth.db.pool)
        .await?
        .unwrap_or(json!({}));
    let brigade_name = brigade
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let brigade_city = brigade.get("city").and_then(Value::as_str).unwrap_or("");
    let place = if place.is_empty() {
        brigade_city.to_string()
    } else {
        place
    };

    let honor_keys: Vec<String> = awards.iter().map(|a| a.honor.clone()).collect();
    let catalog = sqlx::query(
        r#"select key, name from masterdata.catalog_entry where kind = 'honor' and key = any($1)"#,
    )
    .bind(&honor_keys)
    .fetch_all(&auth.db.pool)
    .await?;
    let honor_name = |key: &str| -> String {
        catalog
            .iter()
            .find(|c| c.get::<String, _>("key") == key)
            .and_then(|c| {
                let name: Value = c.get("name");
                name.get("de").and_then(Value::as_str).map(str::to_string)
            })
            .unwrap_or_else(|| key.to_string())
    };

    let certificates: Vec<Certificate> = awards
        .iter()
        .map(|a| {
            let name = format!("{} {}", a.first_name, a.last_name);
            let date = german_date(&a.awarded_on);
            let honor = honor_name(&a.honor);
            let text = honor_text
                .replace("{honor}", &honor)
                .replace("{name}", &name)
                .replace("{date}", &date);
            let place_and_date = [place.as_str(), &format!("den {date}")]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
            Certificate {
                heading: "Urkunde".into(),
                name,
                text,
                place_and_date,
                signer: signer.clone(),
            }
        })
        .collect();

    let pdf = documents::render_certificates_pdf(&CertificatesOptions {
        title: "Urkunden Ehrungen".into(),
        brigade: brigade_name,
        certificates,
    });
    Ok(documents::file_response(pdf, PDF_CONTENT_TYPE, "Urkunden.pdf", true))
}

/// `POST /api/masterdata/persons/{id}/leave` — ends open memberships; publishes `masterdata.person.left`.
pub async fn leave(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let left_on = f.date("leftOn");
    let exit_reason = f.string_raw("exitReason");
    f.done()?;
    let left_on = left_on.expect("validated");

    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    if person.status == "left" {
        return Err(bad_request("masterdata.alreadyLeft", json!({})));
    }
    assert_nothing_held(&auth.db.pool, id).await?;
    require_catalog(&mut tx, "exit-reason", &exit_reason).await?;
    let actor = HistoryActor::from(&user);

    let person_before = load_fields(&mut tx, PERSON_TABLE, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update masterdata.person
           set status = 'left', left_on = $2, exit_reason = $3, version = version + 1
           where id = $1"#,
    )
    .bind(id)
    .bind(day(&left_on))
    .bind(&exit_reason)
    .execute(&mut *tx)
    .await?;
    record_updated(&mut tx, &actor, PERSON_TABLE, id, None, &person_before, &[]).await?;

    // Open memberships and those ending after the leave date end on that day.
    let memberships: Vec<Uuid> = sqlx::query_scalar(
        r#"select id from masterdata.membership
           where person_id = $1 and ("to" is null or "to"::text > $2)"#,
    )
    .bind(id)
    .bind(&left_on)
    .fetch_all(&mut *tx)
    .await?;
    for mid in memberships {
        let before = load_fields(&mut tx, MEMBERSHIP_TABLE, mid, MEMBERSHIP_RENAMES, &[])
            .await?
            .unwrap_or_default();
        sqlx::query(r#"update masterdata.membership set "to" = $2 where id = $1"#)
            .bind(mid)
            .bind(day(&left_on))
            .execute(&mut *tx)
            .await?;
        record_updated(&mut tx, &actor, MEMBERSHIP_TABLE, mid, Some(person_parent(id)), &before, MEMBERSHIP_RENAMES)
            .await?;
    }

    // Remove the person from department groups (leader and members) in one update per group,
    // matching Nest leave + `@Version` flush (single history/version bump when both change).
    let groups = sqlx::query(
        r#"select id, department_id, leader_id, member_ids from masterdata.department_group"#,
    )
    .fetch_all(&mut *tx)
    .await?;
    let person_key = id.to_string();
    for g in groups {
        let gid: Uuid = g.get("id");
        let dept: Uuid = g.get("department_id");
        let leader_id: Option<Uuid> = g.get("leader_id");
        let members: Value = g.get("member_ids");
        let clear_leader = leader_id == Some(id);
        let filtered_members = members.as_array().map(|arr| {
            arr.iter()
                .filter(|m| m.as_str() != Some(person_key.as_str()))
                .cloned()
                .collect::<Vec<_>>()
        });
        let remove_member = filtered_members
            .as_ref()
            .is_some_and(|f| members.as_array().is_some_and(|a| f.len() != a.len()));
        if !clear_leader && !remove_member {
            continue;
        }
        let before = load_fields(&mut tx, GROUP_TABLE, gid, GROUP_RENAMES, &[])
            .await?
            .unwrap_or_default();
        let next_members = if remove_member {
            Value::Array(filtered_members.unwrap_or_default())
        } else {
            members
        };
        let next_leader: Option<Uuid> = if clear_leader { None } else { leader_id };
        sqlx::query(
            r#"update masterdata.department_group
               set leader_id = $2, member_ids = $3, version = version + 1
               where id = $1"#,
        )
        .bind(gid)
        .bind(next_leader)
        .bind(next_members)
        .execute(&mut *tx)
        .await?;
        record_updated(
            &mut tx,
            &actor,
            GROUP_TABLE,
            gid,
            Some(HistoryParent::new(DEPARTMENT_TABLE, dept)),
            &before,
            GROUP_RENAMES,
        )
        .await?;
    }

    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    events::publish(
        &EventContext::from(&auth),
        names::MASTERDATA_PERSON_LEFT,
        json!({
            "personId": id.to_string(),
            "leftOn": left_on,
            "exitReason": exit_reason,
        }),
    )
    .await;
    Ok(Json(dto))
}

/// `PUT /api/masterdata/persons/{id}/probation`
pub async fn change_probation(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let probation_ends_on = f.date("probationEndsOn");
    let reason = f.string("reason", None, true);
    let decided_on = f.opt_date("decidedOn");
    f.done()?;
    let probation_ends_on = probation_ends_on.expect("validated");
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    if person.status != "probation" {
        return Err(bad_request("masterdata.notInProbation", json!({})));
    }
    let notes: String = sqlx::query_scalar(r#"select notes from masterdata.person where id = $1"#)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let notes = append_note(&notes, &format!("Probezeit / probation → {probation_ends_on}: {reason}"));
    let actor = HistoryActor::from(&user);
    let before = load_fields(&mut tx, PERSON_TABLE, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update masterdata.person
           set probation_ends_on = $2, probation_decided_on = $3, notes = $4, version = version + 1
           where id = $1"#,
    )
    .bind(id)
    .bind(day(&probation_ends_on))
    .bind(decided_on.as_deref().and_then(day))
    .bind(&notes)
    .execute(&mut *tx)
    .await?;
    record_updated(&mut tx, &actor, PERSON_TABLE, id, None, &before, &[]).await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `POST /api/masterdata/persons/{id}/admission`
pub async fn admit(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let decided_on = f.date("decidedOn");
    let reason = f.string("reason", Some(""), false);
    f.done()?;
    let decided_on = decided_on.expect("validated");
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    if person.status != "probation" {
        return Err(bad_request("masterdata.notInProbation", json!({})));
    }
    if person.joined_on.as_deref().is_some_and(|j| decided_on.as_str() < j) {
        return Err(bad_request(
            "masterdata.admissionBeforeJoining",
            json!({ "joinedOn": person.joined_on }),
        ));
    }
    let rules = membership_rules(&auth.db.pool).await?;
    let held: Vec<String> = sqlx::query_scalar(
        r#"select qualification from masterdata.person_qualification
           where person_id = $1 and acquired_on::text <= $2"#,
    )
    .bind(id)
    .bind(&decided_on)
    .fetch_all(&mut *tx)
    .await?;
    let held: std::collections::HashSet<_> = held.into_iter().collect();
    let missing: Vec<&String> = rules
        .probation_qualifications
        .iter()
        .filter(|q| !held.contains(*q))
        .collect();
    let probation_ends: Option<String> =
        sqlx::query_scalar(r#"select probation_ends_on::text from masterdata.person where id = $1"#)
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    let early = probation_ends.as_deref().is_some_and(|e| decided_on.as_str() < e);
    if (early || !missing.is_empty()) && reason.is_empty() {
        return Err(bad_request(
            "masterdata.admissionReasonRequired",
            json!({ "probationEndsOn": probation_ends, "missing": missing }),
        ));
    }
    let notes: String = sqlx::query_scalar(r#"select notes from masterdata.person where id = $1"#)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let notes = if reason.is_empty() {
        notes
    } else {
        append_note(&notes, &format!("Aufnahme / admission {decided_on}: {reason}"))
    };
    let actor = HistoryActor::from(&user);
    let before = load_fields(&mut tx, PERSON_TABLE, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update masterdata.person
           set status = 'active', admitted_on = $2, probation_decided_on = $2, notes = $3, version = version + 1
           where id = $1"#,
    )
    .bind(id)
    .bind(day(&decided_on))
    .bind(&notes)
    .execute(&mut *tx)
    .await?;
    record_updated(&mut tx, &actor, PERSON_TABLE, id, None, &before, &[]).await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `POST /api/masterdata/persons/{id}/status`
pub async fn change_status(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let status = f.choice("status", &["active", "passive", "youth", "veterans"], None);
    let _effective_on = f.date("effectiveOn");
    f.done()?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    if person.status == "youth" {
        return Err(bad_request("masterdata.useTransfer", json!({ "transfer": "operational" })));
    }
    if status == "veterans" && person.status != "veterans" {
        return Err(bad_request("masterdata.useTransfer", json!({ "transfer": "veterans" })));
    }
    if !matches!(person.status.as_str(), "active" | "passive") || !matches!(status.as_str(), "active" | "passive") {
        return Err(bad_request(
            "masterdata.statusChangeNotAllowed",
            json!({ "from": person.status, "to": status }),
        ));
    }
    let actor = HistoryActor::from(&user);
    let before = load_fields(&mut tx, PERSON_TABLE, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(r#"update masterdata.person set status = $2, version = version + 1 where id = $1"#)
        .bind(id)
        .bind(&status)
        .execute(&mut *tx)
        .await?;
    record_updated(&mut tx, &actor, PERSON_TABLE, id, None, &before, &[]).await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

async fn transfer_membership(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    scope: &Scope<'_>,
    person: &PersonState,
    person_id: Uuid,
    department_id: Uuid,
    on: &str,
    expected_type: &str,
    ending: &[&str],
) -> ApiResult<()> {
    scope.require_in(PERSONS_WRITE, &department_id.to_string())?;
    let target_type: Option<String> = sqlx::query_scalar(r#"select type from masterdata.department where id = $1"#)
        .bind(department_id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(target_type) = target_type else {
        return Err(bad_request("masterdata.unknownDepartment", json!({})));
    };
    if target_type != expected_type {
        return Err(bad_request(
            "masterdata.wrongDepartmentType",
            json!({ "expected": expected_type }),
        ));
    }
    let before = add_days(on, -1).ok_or_else(|| bad_request("validation.failed", json!({})))?;
    let memberships = sqlx::query(
        r#"select m.id, m.department_id, m."from"::text as "from", m."to"::text as "to", m."primary", d.type
           from masterdata.membership m
           join masterdata.department d on d.id = m.department_id
           where m.person_id = $1"#,
    )
    .bind(person_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut existing: Option<Uuid> = None;
    for m in &memberships {
        let mid: Uuid = m.get("id");
        let dept: Uuid = m.get("department_id");
        let from: String = m.get("from");
        let to: Option<String> = m.get("to");
        let primary: bool = m.get("primary");
        let dtype: String = m.get("type");
        if to.as_deref().is_some_and(|t| t < on) {
            continue;
        }
        if dept == department_id {
            existing = Some(mid);
            continue;
        }
        let ends = ending.contains(&dtype.as_str());
        if ends && from.as_str() >= on {
            return Err(bad_request("masterdata.transferBeforeMembership", json!({ "from": from })));
        }
        if !ends && !primary {
            continue;
        }
        scope.require_in(PERSONS_WRITE, &dept.to_string())?;
        let hist_before = load_fields(conn, MEMBERSHIP_TABLE, mid, MEMBERSHIP_RENAMES, &[])
            .await?
            .unwrap_or_default();
        if ends {
            sqlx::query(r#"update masterdata.membership set "to" = $2 where id = $1"#)
                .bind(mid)
                .bind(day(&before))
                .execute(&mut *conn)
                .await?;
        }
        let keep_primary = primary && ends;
        sqlx::query(r#"update masterdata.membership set "primary" = $2 where id = $1"#)
            .bind(mid)
            .bind(keep_primary)
            .execute(&mut *conn)
            .await?;
        record_updated(
            conn,
            actor,
            MEMBERSHIP_TABLE,
            mid,
            Some(person_parent(person_id)),
            &hist_before,
            MEMBERSHIP_RENAMES,
        )
        .await?;
    }
    if let Some(existing_id) = existing {
        let row = memberships.iter().find(|m| m.get::<Uuid, _>("id") == existing_id).unwrap();
        let from: String = row.get("from");
        let primary: bool = row.get("primary");
        let hist_before = load_fields(conn, MEMBERSHIP_TABLE, existing_id, MEMBERSHIP_RENAMES, &[])
            .await?
            .unwrap_or_default();
        if primary || from.as_str() >= on {
            sqlx::query(r#"update masterdata.membership set "primary" = true, "to" = null where id = $1"#)
                .bind(existing_id)
                .execute(&mut *conn)
                .await?;
            record_updated(
                conn,
                actor,
                MEMBERSHIP_TABLE,
                existing_id,
                Some(person_parent(person_id)),
                &hist_before,
                MEMBERSHIP_RENAMES,
            )
            .await?;
            return Ok(());
        }
        sqlx::query(r#"update masterdata.membership set "to" = $2 where id = $1"#)
            .bind(existing_id)
            .bind(day(&before))
            .execute(&mut *conn)
            .await?;
        record_updated(
            conn,
            actor,
            MEMBERSHIP_TABLE,
            existing_id,
            Some(person_parent(person_id)),
            &hist_before,
            MEMBERSHIP_RENAMES,
        )
        .await?;
    }
    let _ = person;
    let new_id = Uuid::now_v7();
    sqlx::query(
        r#"insert into masterdata.membership (id, person_id, department_id, "from", "to", "primary")
           values ($1, $2, $3, $4, null, true)"#,
    )
    .bind(new_id)
    .bind(person_id)
    .bind(department_id)
    .bind(day(on))
    .execute(&mut *conn)
    .await?;
    record_created(
        conn,
        actor,
        MEMBERSHIP_TABLE,
        new_id,
        Some(person_parent(person_id)),
        MEMBERSHIP_RENAMES,
    )
    .await?;
    Ok(())
}

/// `POST /api/masterdata/persons/{id}/transfer-to-operational`
pub async fn transfer_to_operational(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let department_id = f.uuid("departmentId");
    let on = f.date("on");
    let has_probation_key = f.has_key("probationEndsOn");
    let probation_ends_on = f.opt_date("probationEndsOn");
    let reason = f.string("reason", Some(""), false);
    let decided_on = f.opt_date("decidedOn");
    if !has_probation_key {
        f.fail("probationEndsOn", "invalid_type", "Invalid input: expected string, received undefined");
    }
    if let (Some(on_), Some(p_)) = (on.as_deref(), probation_ends_on.as_deref()) {
        if p_ < on_ {
            f.fail("probationEndsOn", "custom", "Probation ends before the transfer");
        }
    }
    f.done()?;
    let department_id = department_id.expect("validated");
    let on = on.expect("validated");
    if on.as_str() > berlin_today().as_str() {
        return Err(bad_request("masterdata.transferInFuture", json!({})));
    }
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    if person.status != "youth" {
        return Err(bad_request("masterdata.transferNotAllowed", json!({ "from": person.status })));
    }
    let rules = membership_rules(&auth.db.pool).await?;
    if let Some(birth) = person.birth_date.as_deref() {
        if age_on(birth, &on) < rules.minimum_age_operational {
            return Err(bad_request(
                "masterdata.belowMinimumAge",
                json!({ "age": rules.minimum_age_operational }),
            ));
        }
    }
    let regular = probation_end(&on, rules.probation_months).unwrap_or_default();
    if (probation_ends_on.is_none() || probation_ends_on.as_deref().is_some_and(|p| p < regular.as_str())) && reason.is_empty()
    {
        return Err(bad_request("masterdata.probationReasonRequired", json!({})));
    }
    let actor = HistoryActor::from(&user);
    transfer_membership(&mut tx, &actor, &scope, &person, id, department_id, &on, "operational", &["youth"]).await?;
    let notes: String = sqlx::query_scalar(r#"select notes from masterdata.person where id = $1"#)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let notes = if reason.is_empty() {
        notes
    } else {
        append_note(
            &notes,
            &format!(
                "Übernahme in Einsatzabteilung {on}, Probezeit / probation {}: {reason}",
                probation_ends_on.as_deref().unwrap_or("–")
            ),
        )
    };
    let before = load_fields(&mut tx, PERSON_TABLE, id, &[], &[]).await?.unwrap_or_default();
    if let Some(ends) = &probation_ends_on {
        sqlx::query(
            r#"update masterdata.person set
                 status = 'probation', probation_ends_on = $2, probation_decided_on = $3, admitted_on = null,
                 notes = $4, version = version + 1
               where id = $1"#,
        )
        .bind(id)
        .bind(day(ends))
        .bind(decided_on.as_deref().and_then(day))
        .bind(&notes)
        .execute(&mut *tx)
        .await?;
    } else {
        let admitted = decided_on.clone().unwrap_or_else(|| on.clone());
        sqlx::query(
            r#"update masterdata.person set
                 status = 'active', probation_ends_on = null, probation_decided_on = $2, admitted_on = $3,
                 notes = $4, version = version + 1
               where id = $1"#,
        )
        .bind(id)
        .bind(decided_on.as_deref().and_then(day))
        .bind(day(&admitted))
        .bind(&notes)
        .execute(&mut *tx)
        .await?;
    }
    record_updated(&mut tx, &actor, PERSON_TABLE, id, None, &before, &[]).await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `POST /api/masterdata/persons/{id}/transfer-to-veterans`
pub async fn transfer_to_veterans(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let department_id = f.uuid("departmentId");
    let on = f.date("on");
    let decided_on = f.opt_date("decidedOn");
    f.done()?;
    let department_id = department_id.expect("validated");
    let on = on.expect("validated");
    if on.as_str() > berlin_today().as_str() {
        return Err(bad_request("masterdata.transferInFuture", json!({})));
    }
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    if !matches!(person.status.as_str(), "active" | "passive") {
        return Err(bad_request("masterdata.transferNotAllowed", json!({ "from": person.status })));
    }
    assert_nothing_held(&auth.db.pool, id).await?;
    let actor = HistoryActor::from(&user);
    transfer_membership(
        &mut tx,
        &actor,
        &scope,
        &person,
        id,
        department_id,
        &on,
        "veterans",
        &["operational", "command"],
    )
    .await?;
    let notes: String = sqlx::query_scalar(r#"select notes from masterdata.person where id = $1"#)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let notes = if let Some(decided) = &decided_on {
        append_note(&notes, &format!("Übernahme in Altersabteilung {on}, beschlossen / decided {decided}"))
    } else {
        notes
    };
    let before = load_fields(&mut tx, PERSON_TABLE, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(r#"update masterdata.person set status = 'veterans', notes = $2, version = version + 1 where id = $1"#)
        .bind(id)
        .bind(&notes)
        .execute(&mut *tx)
        .await?;
    record_updated(&mut tx, &actor, PERSON_TABLE, id, None, &before, &[]).await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}
