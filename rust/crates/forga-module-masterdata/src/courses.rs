//! Courses, runs, nominations and attendances (Nest `CoursesController`).
//!
//! Run nomination/attendance counts follow Nest `runDtos`: only persons the planner may see.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use axum_extra::extract::CookieJar;
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use forga_core::events::{self, names, EventContext};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{
    load_fields, record_created, record_deleted, record_updated, HistoryActor, HistoryParent,
};
use forga_core::validate::berlin_today;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgConnection, PgPool, Row};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use crate::common::{
    bad_request, conflict, forbidden_with, not_found, Scope, CATALOGS_MANAGE, COURSES_PLAN, PERSONS_READ,
    PERSONS_WRITE,
};
use crate::form::open;
use crate::persons_write::{
    add_months, age_on, assert_not_before_birth, can_person, day, load_person, PersonState,
};

pub(crate) const OPEN_NOMINATION: &[&str] = &["nominated", "registered", "confirmed"];
const CLOSED_BY_ATTENDANCE: &[&str] = &["completed", "failed"];
const LEVELS: &[&str] = &["municipal", "district", "state-school"];
const STATUSES: &[&str] = &["probation", "active", "passive", "youth", "veterans"];
const COURSE_TABLE: &str = "masterdata.course";
const RUN_TABLE: &str = "masterdata.course_run";
const ATTENDANCE_TABLE: &str = "masterdata.course_attendance";
const NOMINATION_TABLE: &str = "masterdata.course_nomination";
const QUALIFICATION_TABLE: &str = "masterdata.person_qualification";
const PERSON_TABLE: &str = "masterdata.person";
const RUN_RENAMES: &[(&str, &str)] = &[("courseId", "course")];
const ATTENDANCE_RENAMES: &[(&str, &str)] = &[("personId", "person"), ("courseId", "course"), ("runId", "run")];
const NOMINATION_RENAMES: &[(&str, &str)] =
    &[("personId", "person"), ("courseId", "course"), ("runId", "run")];
const QUALIFICATION_RENAMES: &[(&str, &str)] = &[("personId", "person"), ("courseAttendanceId", "courseAttendance")];
const COURSE_SELECT: &str = r#"select id, key, name, level, grants_qualifications, prerequisites, required_qualifications,
       minimum_age, allowed_statuses, targets, describe, active, sort_order, version from masterdata.course"#;

fn person_parent(person: Uuid) -> HistoryParent {
    HistoryParent::new(PERSON_TABLE, person)
}

fn course_parent(course: Uuid) -> HistoryParent {
    HistoryParent::new(COURSE_TABLE, course)
}

fn is_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn course_json(r: &sqlx::postgres::PgRow) -> Value {
    let allowed: Value = r.get("allowed_statuses");
    let allowed = if allowed.as_array().map(|a| a.is_empty()).unwrap_or(true) {
        json!(["probation", "active"])
    } else {
        allowed
    };
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "key": r.get::<String, _>("key"),
        "name": r.get::<Value, _>("name"),
        "level": r.get::<String, _>("level"),
        "grantsQualifications": r.get::<Value, _>("grants_qualifications"),
        "prerequisites": r.get::<Value, _>("prerequisites"),
        "requiredQualifications": r.get::<Value, _>("required_qualifications"),
        "minimumAge": r.get::<Option<i32>, _>("minimum_age"),
        "allowedStatuses": allowed,
        "targets": r.get::<Value, _>("targets"),
        "describe": r.get::<bool, _>("describe"),
        "active": r.get::<bool, _>("active"),
        "sortOrder": r.get::<i32, _>("sort_order"),
        "version": r.get::<i32, _>("version"),
    })
}

fn attendance_description(describe: bool, key: &str, name: &Value, text: &str) -> Option<String> {
    if !describe {
        return Some(String::new());
    }
    let description: String = text.trim().chars().take(200).collect();
    if description.is_empty() {
        return None;
    }
    let names = [
        key,
        name.get("de").and_then(Value::as_str).unwrap_or(""),
        name.get("en").and_then(Value::as_str).unwrap_or(""),
    ];
    if names.iter().any(|n| n.eq_ignore_ascii_case(&description)) {
        return None;
    }
    Some(description)
}

fn attendance_json(r: &sqlx::postgres::PgRow) -> Value {
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "personId": r.get::<Uuid, _>("person_id").to_string(),
        "course": r.get::<String, _>("course_key"),
        "runId": r.get::<Option<Uuid>, _>("run_id").map(|id| id.to_string()),
        "startsOn": r.get::<String, _>("starts_on"),
        "endsOn": r.get::<Option<String>, _>("ends_on"),
        "result": r.get::<String, _>("result"),
        "location": r.get::<String, _>("location"),
        "notes": r.get::<String, _>("notes"),
        "description": r.get::<String, _>("description"),
    })
}

fn nomination_json(r: &sqlx::postgres::PgRow) -> Value {
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "personId": r.get::<Uuid, _>("person_id").to_string(),
        "course": r.get::<String, _>("course_key"),
        "priority": r.get::<i32, _>("priority"),
        "desiredPeriod": r.get::<String, _>("desired_period"),
        "status": r.get::<String, _>("status"),
        "notes": r.get::<String, _>("notes"),
        "runId": r.get::<Option<Uuid>, _>("run_id").map(|id| id.to_string()),
        "createdAt": r.get::<chrono::DateTime<chrono::Utc>, _>("created_at")
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "version": r.get::<i32, _>("version"),
    })
}

async fn require_catalog_keys(conn: &mut PgConnection, keys: &[String]) -> ApiResult<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let unique: Vec<String> = keys.iter().cloned().collect::<HashSet<_>>().into_iter().collect();
    let found: i64 = sqlx::query_scalar(
        r#"select count(*) from masterdata.catalog_entry
           where kind = 'qualification' and key = any($1) and active"#,
    )
    .bind(&unique)
    .fetch_one(conn)
    .await?;
    if found as usize != unique.len() {
        return Err(bad_request("catalog.unknownKey", json!({ "kind": "qualification", "keys": keys })));
    }
    Ok(())
}

async fn load_course_by_key(conn: &mut PgConnection, key: &str) -> ApiResult<sqlx::postgres::PgRow> {
    sqlx::query(sqlx::AssertSqlSafe(format!("{COURSE_SELECT} where key = $1")))
        .bind(key)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| bad_request("catalog.unknownKey", json!({ "kind": "course", "key": key })))
}

async fn load_for_attendance(
    auth: &AuthState,
    scope: &Scope<'_>,
    user: &forga_core::auth::AuthedUser,
    conn: &mut PgConnection,
    id: Uuid,
) -> ApiResult<PersonState> {
    let person = load_person(auth, scope, user, conn, id, PERSONS_READ).await?;
    if !can_person(scope, PERSONS_WRITE, &person) && !can_person(scope, COURSES_PLAN, &person) {
        return Err(forbidden_with("auth.forbidden", &[PERSONS_WRITE, COURSES_PLAN], json!({})));
    }
    Ok(person)
}

pub async fn list_courses(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let _user = require_user(&auth, &jar, &headers).await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!("{COURSE_SELECT} order by sort_order, key"))).fetch_all(&auth.db.pool).await?;
    Ok(Json(Value::Array(rows.iter().map(course_json).collect())))
}

type CourseParsed = (String, Value, String, Vec<String>, Vec<String>, Vec<String>, Option<i32>, Vec<String>, Value, bool, bool, i32);

fn parse_course(body: &Value) -> ApiResult<CourseParsed> {
    let mut f = open(body)?;
    let key = match f.raw("key") {
        Some(Value::String(k)) if is_key(k) => k.clone(),
        Some(Value::String(_)) => { f.fail("key", "invalid_format", "Invalid string"); String::new() }
        _ => { f.fail("key", "invalid_type", "Invalid input: expected string"); String::new() }
    };
    let mut name = json!({});
    if let Some(mut n) = f.child("name") {
        name = json!({ "de": n.string_raw("de"), "en": n.string_raw("en") });
        f.absorb(n);
    } else {
        f.fail("name", "invalid_type", "Invalid input: expected object");
    }
    let level = f.choice("level", LEVELS, None);
    let as_str_vec = |v: &Value| -> Vec<String> {
        v.as_array()
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    };
    let grants = as_str_vec(&f.raw("grantsQualifications").cloned().unwrap_or(json!([])));
    let prereq = as_str_vec(&f.raw("prerequisites").cloned().unwrap_or(json!([])));
    let required = as_str_vec(&f.raw("requiredQualifications").cloned().unwrap_or(json!([])));
    let minimum_age = f.opt_int("minimumAge", 0, 99);
    let allowed = as_str_vec(&f.raw("allowedStatuses").cloned().unwrap_or(json!(["probation", "active"])));
    let allowed = if allowed.is_empty() { vec!["probation".into(), "active".into()] } else { allowed };
    if allowed.iter().any(|s| !STATUSES.contains(&s.as_str())) {
        f.fail("allowedStatuses", "invalid_enum_value", "Invalid status");
    }
    let targets = f.raw("targets").cloned().unwrap_or(json!({}));
    let describe = f.boolean("describe", false);
    let active = f.boolean("active", true);
    let sort_order = f.int("sortOrder", 0, i32::MIN as i64, i32::MAX as i64);
    f.done()?;
    Ok((key, name, level, grants, prereq, required, minimum_age, allowed, targets, describe, active, sort_order))
}

async fn validate_course(conn: &mut PgConnection, key: &str, grants: &[String], required: &[String], prereq: &[String], targets: &Value) -> ApiResult<()> {
    let mut keys = grants.to_vec();
    keys.extend(required.iter().cloned());
    require_catalog_keys(conn, &keys).await?;
    if prereq.iter().any(|p| p == key) {
        return Err(bad_request("masterdata.courseOwnPrerequisite", json!({})));
    }
    if !prereq.is_empty() {
        let unique: Vec<String> = prereq.iter().cloned().collect::<HashSet<_>>().into_iter().collect();
        let found: i64 = sqlx::query_scalar(r#"select count(*) from masterdata.course where key = any($1)"#).bind(&unique).fetch_one(&mut *conn).await?;
        if found as usize != unique.len() {
            return Err(bad_request("catalog.unknownKey", json!({ "kind": "course", "keys": prereq })));
        }
    }
    let depts: Vec<String> = targets.as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    if !depts.is_empty() {
        let ids: Vec<Uuid> = depts.iter().filter_map(|s| Uuid::parse_str(s).ok()).collect();
        if ids.len() != depts.len() {
            return Err(bad_request("masterdata.unknownDepartment", json!({})));
        }
        let found: i64 = sqlx::query_scalar(r#"select count(*) from masterdata.department where id = any($1)"#).bind(&ids).fetch_one(&mut *conn).await?;
        if found as usize != ids.len() {
            return Err(bad_request("masterdata.unknownDepartment", json!({})));
        }
    }
    Ok(())
}

async fn insert_course(conn: &mut PgConnection, p: &CourseParsed) -> ApiResult<Uuid> {
    let id = Uuid::now_v7();
    let (key, name, level, grants, prereq, required, minimum_age, allowed, targets, describe, active, sort_order) = p;
    sqlx::query(
        r#"insert into masterdata.course
           (id, key, name, level, grants_qualifications, prerequisites, required_qualifications,
            minimum_age, allowed_statuses, targets, describe, active, sort_order, version)
           values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,1)"#,
    )
    .bind(id).bind(key).bind(name).bind(level)
    .bind(json!(grants)).bind(json!(prereq)).bind(json!(required))
    .bind(minimum_age).bind(json!(allowed)).bind(targets)
    .bind(describe).bind(active).bind(sort_order)
    .execute(conn).await?;
    Ok(id)
}

pub async fn create_course(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, CATALOGS_MANAGE).await?;
    let parsed = parse_course(&body)?;
    let mut tx = auth.db.pool.begin().await?;
    let taken: bool = sqlx::query_scalar(r#"select exists(select 1 from masterdata.course where key = $1)"#).bind(&parsed.0).fetch_one(&mut *tx).await?;
    if taken { return Err(conflict("catalog.keyTaken", json!({ "key": parsed.0 }))); }
    validate_course(&mut tx, &parsed.0, &parsed.3, &parsed.5, &parsed.4, &parsed.8).await?;
    let id = insert_course(&mut tx, &parsed).await?;
    record_created(&mut tx, &HistoryActor::from(&user), COURSE_TABLE, id, None, &[]).await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("{COURSE_SELECT} where id = $1"))).bind(id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(course_json(&row)))
}

pub async fn update_course(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<Uuid>, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, CATALOGS_MANAGE).await?;
    let parsed = parse_course(&body)?;
    let mut tx = auth.db.pool.begin().await?;
    let existing = sqlx::query(sqlx::AssertSqlSafe(format!("{COURSE_SELECT} where id = $1"))).bind(id).fetch_optional(&mut *tx).await?.ok_or_else(not_found)?;
    if existing.get::<String, _>("key") != parsed.0 {
        return Err(bad_request("catalog.keyImmutable", json!({})));
    }
    validate_course(&mut tx, &parsed.0, &parsed.3, &parsed.5, &parsed.4, &parsed.8).await?;
    let actor = HistoryActor::from(&user);
    let before = load_fields(&mut tx, COURSE_TABLE, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update masterdata.course set name=$2, level=$3, grants_qualifications=$4, prerequisites=$5,
           required_qualifications=$6, minimum_age=$7, allowed_statuses=$8, targets=$9, describe=$10,
           active=$11, sort_order=$12, version=version+1 where id=$1"#,
    )
    .bind(id).bind(&parsed.1).bind(&parsed.2).bind(json!(parsed.3)).bind(json!(parsed.4)).bind(json!(parsed.5))
    .bind(parsed.6).bind(json!(parsed.7)).bind(&parsed.8).bind(parsed.9).bind(parsed.10).bind(parsed.11)
    .execute(&mut *tx).await?;
    record_updated(&mut tx, &actor, COURSE_TABLE, id, None, &before, &[]).await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("{COURSE_SELECT} where id = $1"))).bind(id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(course_json(&row)))
}

fn bw_template() -> Vec<Value> {
    let courses: &[(&str, &str, &str, &str, &[&str], &[&str], &[&str], bool, Option<i32>)] = &[
        ("truppmann-1", "Truppmann Teil 1", "Basic training part 1", "district", &["truppmann-1"], &[], &["probation", "active", "youth"], false, None),
        ("truppmann-2", "Truppmann Teil 2", "Basic training part 2", "municipal", &["truppmann-2"], &["truppmann-1"], &["probation", "active"], false, None),
        ("radio-operator", "Sprechfunker", "Radio operator", "district", &["radio-operator"], &["truppmann-1"], &["probation", "active"], false, None),
        ("breathing-apparatus", "Atemschutzgeräteträger", "Breathing apparatus wearer", "district", &["breathing-apparatus"], &["truppmann-1"], &["probation", "active"], false, Some(18)),
        ("machinist", "Maschinisten", "Pump operator", "district", &["machinist"], &["truppmann-1"], &["probation", "active"], false, None),
        ("squad-leader", "Truppführer", "Squad leader", "district", &["squad-leader"], &["truppmann-2"], &["probation", "active"], false, None),
        ("group-leader", "Gruppenführer", "Group leader", "state-school", &["group-leader"], &["squad-leader"], &["probation", "active"], false, None),
        ("platoon-leader", "Zugführer", "Platoon leader", "state-school", &["platoon-leader"], &["group-leader"], &["probation", "active"], false, None),
        ("unit-leader", "Verbandsführer", "Unit leader", "state-school", &["unit-leader"], &["platoon-leader"], &["probation", "active"], false, None),
        ("chemical-suit", "CSA-Träger", "Chemical protection suit wearer", "district", &["chemical-suit"], &["breathing-apparatus"], &["probation", "active"], false, None),
        ("aerial-ladder-operator", "Fachkunde Maschinisten Drehleiter", "Aerial ladder operator", "state-school", &["aerial-ladder-operator"], &["machinist"], &["probation", "active"], false, None),
        ("equipment-officer", "Gerätewart", "Equipment officer", "state-school", &["equipment-officer"], &[], &["probation", "active"], false, None),
        ("breathing-apparatus-officer", "Atemschutzgerätewart", "Breathing apparatus officer", "state-school", &["breathing-apparatus-officer"], &["breathing-apparatus"], &["probation", "active"], false, None),
        ("youth-group-leader", "Jugendgruppenleiter", "Youth group leader", "district", &["youth-group-leader"], &[], &["probation", "active"], false, None),
        ("other-course", "Anderer Lehrgang", "Other course", "municipal", &[], &[], &["probation", "active"], true, None),
    ];
    courses.iter().enumerate().map(|(i, (key, de, en, level, grants, pre, statuses, describe, age))| {
        json!({
            "key": key, "name": {"de": de, "en": en}, "level": level,
            "grantsQualifications": grants, "prerequisites": pre, "requiredQualifications": [],
            "minimumAge": age, "allowedStatuses": statuses, "targets": {}, "describe": describe,
            "active": true, "sortOrder": (i as i32 + 1) * 10,
        })
    }).collect()
}

pub async fn apply_bw_template(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, CATALOGS_MANAGE).await?;
    let mut tx = auth.db.pool.begin().await?;
    let existing: HashSet<String> = sqlx::query_scalar(r#"select key from masterdata.course"#).fetch_all(&mut *tx).await?.into_iter().collect();
    let actor = HistoryActor::from(&user);
    let mut added = 0;
    for course in bw_template() {
        let key = course["key"].as_str().unwrap().to_string();
        if existing.contains(&key) { continue; }
        let parsed = parse_course(&course)?;
        require_catalog_keys(&mut tx, &parsed.3).await?;
        let id = insert_course(&mut tx, &parsed).await?;
        record_created(&mut tx, &actor, COURSE_TABLE, id, None, &[]).await?;
        added += 1;
    }
    tx.commit().await?;
    Ok(Json(json!({ "added": added })))
}

pub async fn list_attendances(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PERSONS_READ).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let _ = load_person(&auth, &scope, &user, &mut conn, id, PERSONS_READ).await?;
    let rows = sqlx::query(
        r#"select a.id, a.person_id, c.key as course_key, a.run_id, a.starts_on::text as starts_on,
                  a.ends_on::text as ends_on, a.result, a.location, a.notes, a.description
           from masterdata.course_attendance a join masterdata.course c on c.id = a.course_id
           where a.person_id = $1 order by a.starts_on"#,
    ).bind(id).fetch_all(&mut *conn).await?;
    Ok(Json(Value::Array(rows.iter().map(attendance_json).collect())))
}

async fn record_attendance(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    person: &PersonState,
    person_id: Uuid,
    course: &sqlx::postgres::PgRow,
    starts_on: &str,
    ends_on: Option<&str>,
    result: &str,
    location: &str,
    notes: &str,
    description_in: &str,
    run_id: Option<Uuid>,
    confirm_held: bool,
) -> ApiResult<(Uuid, Vec<Value>)> {
    let today = berlin_today();
    let passed = result == "passed";
    let passed_on = ends_on.unwrap_or(starts_on);
    if passed && passed_on > today.as_str() { return Err(bad_request("masterdata.courseNotFinished", json!({}))); }
    if starts_on > today.as_str() { return Err(bad_request("masterdata.attendanceInFuture", json!({}))); }
    assert_not_before_birth(person.birth_date.as_deref(), &[Some(starts_on)])?;
    let describe: bool = course.get("describe");
    let key: String = course.get("key");
    let name: Value = course.get("name");
    let description = attendance_description(describe, &key, &name, description_in)
        .ok_or_else(|| bad_request("masterdata.descriptionRequired", json!({})))?;
    let course_id: Uuid = course.get("id");
    if passed {
        let exists: bool = if describe {
            sqlx::query_scalar(r#"select exists(select 1 from masterdata.course_attendance where person_id=$1 and course_id=$2 and result='passed' and description=$3)"#)
                .bind(person_id).bind(course_id).bind(&description).fetch_one(&mut *conn).await?
        } else {
            sqlx::query_scalar(r#"select exists(select 1 from masterdata.course_attendance where person_id=$1 and course_id=$2 and result='passed')"#)
                .bind(person_id).bind(course_id).fetch_one(&mut *conn).await?
        };
        if exists { return Err(conflict("masterdata.coursePassedAlready", json!({}))); }
    }
    let grants: Vec<String> = course.get::<Value, _>("grants_qualifications").as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let valid: HashSet<String> = sqlx::query_scalar(
        r#"select qualification from masterdata.person_qualification
           where person_id=$1 and acquired_on::text <= $2 and (valid_until is null or valid_until::text >= $2)"#,
    ).bind(person_id).bind(passed_on).fetch_all(&mut *conn).await?.into_iter().collect();
    let held = !grants.is_empty() && grants.iter().all(|g| valid.contains(g));
    if passed && held && !confirm_held { return Err(conflict("masterdata.qualificationsHeld", json!({}))); }
    let attendance_id = Uuid::now_v7();
    sqlx::query(
        r#"insert into masterdata.course_attendance
           (id, person_id, course_id, run_id, starts_on, ends_on, result, location, notes, description)
           values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)"#,
    )
    .bind(attendance_id).bind(person_id).bind(course_id).bind(run_id)
    .bind(day(starts_on)).bind(ends_on.and_then(day)).bind(result).bind(location).bind(notes).bind(&description)
    .execute(&mut *conn).await?;
    record_created(
        conn,
        actor,
        ATTENDANCE_TABLE,
        attendance_id,
        Some(person_parent(person_id)),
        ATTENDANCE_RENAMES,
    )
    .await?;
    let open = sqlx::query(
        r#"select n.id, n.run_id, r.starts_on::text as run_starts
           from masterdata.course_nomination n left join masterdata.course_run r on r.id = n.run_id
           where n.person_id=$1 and n.course_id=$2 and n.status = any($3)"#,
    ).bind(person_id).bind(course_id).bind(OPEN_NOMINATION).fetch_all(&mut *conn).await?;
    let mut events = Vec::new();
    if !passed {
        for n in open {
            let run: Option<Uuid> = n.get("run_id");
            let run_starts: Option<String> = n.get("run_starts");
            let same = run.is_none() || run == run_id || run_starts.as_deref().is_some_and(|s| s <= starts_on);
            if same {
                let nid: Uuid = n.get("id");
                let before = load_fields(conn, NOMINATION_TABLE, nid, NOMINATION_RENAMES, &[])
                    .await?
                    .unwrap_or_default();
                // Nest `CourseNomination.version` (`@Version`) bumps on flush when status/attendance change.
                sqlx::query(r#"update masterdata.course_nomination set status='failed', attendance_id=$2, version=version+1 where id=$1"#)
                    .bind(nid).bind(attendance_id.to_string()).execute(&mut *conn).await?;
                record_updated(conn, actor, NOMINATION_TABLE, nid, Some(person_parent(person_id)), &before, NOMINATION_RENAMES)
                    .await?;
            }
        }
        return Ok((attendance_id, events));
    }
    for n in &open {
        let nid: Uuid = n.get("id");
        let before = load_fields(conn, NOMINATION_TABLE, nid, NOMINATION_RENAMES, &[])
            .await?
            .unwrap_or_default();
        sqlx::query(r#"update masterdata.course_nomination set status='completed', attendance_id=$2, version=version+1 where id=$1"#)
            .bind(nid).bind(attendance_id.to_string()).execute(&mut *conn).await?;
        record_updated(conn, actor, NOMINATION_TABLE, nid, Some(person_parent(person_id)), &before, NOMINATION_RENAMES)
            .await?;
    }
    if held { return Ok((attendance_id, events)); }
    let mut granted = Vec::new();
    for g in grants.iter().filter(|g| !valid.contains(*g)) {
        let months: Option<i32> = sqlx::query_scalar(
            r#"select (attributes->>'validityMonths')::int from masterdata.catalog_entry where kind='qualification' and key=$1"#,
        ).bind(g).fetch_optional(&mut *conn).await?.flatten();
        let until = months.and_then(|m| add_months(passed_on, m));
        let qid = Uuid::now_v7();
        sqlx::query(
            r#"insert into masterdata.person_qualification
               (id, person_id, qualification, acquired_on, valid_until, course_attendance_id, notes)
               values ($1,$2,$3,$4,$5,$6,'')"#,
        )
        .bind(qid).bind(person_id).bind(g).bind(day(passed_on))
        .bind(until.as_deref().and_then(day)).bind(attendance_id.to_string())
        .execute(&mut *conn).await?;
        record_created(
            conn,
            actor,
            QUALIFICATION_TABLE,
            qid,
            Some(person_parent(person_id)),
            QUALIFICATION_RENAMES,
        )
        .await?;
        granted.push(g.clone());
    }
    let course_name = name.get("de").and_then(Value::as_str).unwrap_or(&key);
    let label = if description.is_empty() { course_name.to_string() } else { format!("{course_name}: {description}") };
    events.push(json!({
        "personId": person_id.to_string(), "course": key, "courseName": label,
        "passedOn": passed_on, "attendanceId": attendance_id.to_string(), "granted": granted,
    }));
    Ok((attendance_id, events))
}

async fn publish_passed(auth: &AuthState, events: Vec<Value>) {
    let ctx = EventContext::from(auth);
    for e in events {
        events::publish(&ctx, names::MASTERDATA_COURSE_PASSED, json!({
            "personId": e["personId"], "course": e["course"], "courseName": e["courseName"],
            "passedOn": e["passedOn"], "attendanceId": e["attendanceId"],
        })).await;
        if let Some(granted) = e.get("granted").and_then(Value::as_array) {
            for g in granted {
                events::publish(&ctx, names::MASTERDATA_QUALIFICATION_CHANGED, json!({
                    "personId": e["personId"], "qualification": g,
                })).await;
            }
        }
    }
}

pub async fn add_attendance(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<Uuid>, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_READ).await?;
    let mut f = open(&body)?;
    let course_key = f.string_raw("course");
    let starts_on = f.date("startsOn");
    let ends_on = f.opt_date("endsOn");
    let result = f.choice("result", &["passed", "failed"], None);
    let location = f.string("location", Some(""), false);
    let notes = f.text("notes", "");
    let description = f.string("description", Some(""), false);
    let confirm_held = f.boolean("confirmHeld", false);
    if starts_on.as_deref().is_some_and(|d| d < "1900-01-01") {
        f.fail("startsOn", "custom", "Before 1900");
    }
    if ends_on.as_deref().is_some_and(|d| d < "1900-01-01") {
        f.fail("endsOn", "custom", "Before 1900");
    }
    if let (Some(a), Some(b)) = (starts_on.as_deref(), ends_on.as_deref()) {
        if b < a {
            f.fail("endsOn", "custom", "End before start");
        }
    }
    f.done()?;
    let starts_on = starts_on.expect("validated");
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let person = load_for_attendance(&auth, &scope, &user, &mut tx, id).await?;
    let course = load_course_by_key(&mut tx, &course_key).await?;
    let actor = HistoryActor::from(&user);
    let (attendance_id, events) = record_attendance(
        &mut tx, &actor, &person, id, &course, &starts_on, ends_on.as_deref(), &result, &location, &notes, &description, None, confirm_held,
    ).await?;
    let row = sqlx::query(
        r#"select a.id, a.person_id, c.key as course_key, a.run_id, a.starts_on::text as starts_on,
                  a.ends_on::text as ends_on, a.result, a.location, a.notes, a.description
           from masterdata.course_attendance a join masterdata.course c on c.id=a.course_id where a.id=$1"#,
    ).bind(attendance_id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    publish_passed(&auth, events).await;
    Ok(Json(attendance_json(&row)))
}

pub async fn remove_attendance(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path((id, attendance_id)): Path<(Uuid, Uuid)>) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_READ).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let _ = load_for_attendance(&auth, &scope, &user, &mut tx, id).await?;
    let att = sqlx::query(
        r#"select a.result, c.key as course_key from masterdata.course_attendance a
           join masterdata.course c on c.id=a.course_id where a.id=$1 and a.person_id=$2"#,
    ).bind(attendance_id).bind(id).fetch_optional(&mut *tx).await?.ok_or_else(not_found)?;
    let actor = HistoryActor::from(&user);
    let quals: Vec<Uuid> = sqlx::query_scalar(
        r#"select id from masterdata.person_qualification where course_attendance_id=$1"#,
    )
    .bind(attendance_id.to_string())
    .fetch_all(&mut *tx)
    .await?;
    let granted: Vec<String> = sqlx::query_scalar(r#"select qualification from masterdata.person_qualification where course_attendance_id=$1"#)
        .bind(attendance_id.to_string()).fetch_all(&mut *tx).await?;
    for qid in quals {
        record_deleted(&mut tx, &actor, QUALIFICATION_TABLE, qid, Some(person_parent(id))).await?;
    }
    sqlx::query(r#"delete from masterdata.person_qualification where course_attendance_id=$1"#).bind(attendance_id.to_string()).execute(&mut *tx).await?;
    let noms: Vec<Uuid> = sqlx::query_scalar(
        r#"select id from masterdata.course_nomination where attendance_id=$1"#,
    )
    .bind(attendance_id.to_string())
    .fetch_all(&mut *tx)
    .await?;
    for nid in noms {
        let before = load_fields(&mut tx, NOMINATION_TABLE, nid, NOMINATION_RENAMES, &[])
            .await?
            .unwrap_or_default();
        // Nest reopen on attendance delete flushes nomination → `@Version` bump.
        sqlx::query(r#"update masterdata.course_nomination set status='confirmed', attendance_id=null, version=version+1 where id=$1"#)
            .bind(nid)
            .execute(&mut *tx)
            .await?;
        record_updated(&mut tx, &actor, NOMINATION_TABLE, nid, Some(person_parent(id)), &before, NOMINATION_RENAMES)
            .await?;
    }
    let passed = att.get::<String, _>("result") == "passed";
    let course: String = att.get("course_key");
    record_deleted(&mut tx, &actor, ATTENDANCE_TABLE, attendance_id, Some(person_parent(id))).await?;
    sqlx::query(r#"delete from masterdata.course_attendance where id=$1"#).bind(attendance_id).execute(&mut *tx).await?;
    tx.commit().await?;
    let ctx = EventContext::from(&auth);
    if passed {
        events::publish(&ctx, names::MASTERDATA_COURSE_REVOKED, json!({
            "personId": id.to_string(), "course": course, "attendanceId": attendance_id.to_string(),
        })).await;
    }
    for q in granted.into_iter().collect::<HashSet<_>>() {
        events::publish(&ctx, names::MASTERDATA_QUALIFICATION_CHANGED, json!({ "personId": id.to_string(), "qualification": q })).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn record_results(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_READ).await?;
    let mut f = open(&body)?;
    let course_key = f.string_raw("course");
    let run_id = f.opt_uuid("runId");
    let starts_on = f.opt_date("startsOn");
    let ends_on = f.opt_date("endsOn");
    let location = f.string("location", Some(""), false);
    let description = f.string("description", Some(""), false);
    let confirm_held = f.boolean("confirmHeld", false);
    let results_raw = f.raw("results").cloned().unwrap_or(json!([]));
    f.done()?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let course = load_course_by_key(&mut tx, &course_key).await?;
    let (starts, ends, loc) = if let Some(run) = run_id {
        let row = sqlx::query(r#"select starts_on::text as starts_on, ends_on::text as ends_on, location from masterdata.course_run where id=$1 and course_id=$2"#)
            .bind(run).bind(course.get::<Uuid, _>("id")).fetch_optional(&mut *tx).await?
            .ok_or_else(|| bad_request("masterdata.unknownCourseRun", json!({})))?;
        (row.get::<String, _>("starts_on"), row.get::<Option<String>, _>("ends_on"), row.get::<String, _>("location"))
    } else {
        (starts_on.ok_or_else(|| bad_request("validation.failed", json!({})))?, ends_on, location)
    };
    if attendance_description(course.get("describe"), &course.get::<String, _>("key"), &course.get("name"), &description).is_none() {
        return Err(bad_request("masterdata.descriptionRequired", json!({})));
    }
    let mut seen: HashSet<String> = if let Some(run) = run_id {
        sqlx::query_scalar::<_, Uuid>(r#"select person_id from masterdata.course_attendance where run_id=$1"#)
            .bind(run).fetch_all(&mut *tx).await?.into_iter().map(|id| id.to_string()).collect()
    } else { HashSet::new() };
    let actor = HistoryActor::from(&user);
    let mut recorded = 0i32;
    let mut skipped = Vec::new();
    let mut pending = Vec::new();
    for item in results_raw.as_array().cloned().unwrap_or_default() {
        let person_id = item.get("personId").and_then(Value::as_str).unwrap_or("").to_string();
        let result = item.get("result").and_then(Value::as_str).unwrap_or("passed");
        let notes = item.get("notes").and_then(Value::as_str).unwrap_or("");
        if seen.contains(&person_id) {
            if run_id.is_some() { skipped.push(json!({ "personId": person_id, "code": "masterdata.resultRecordedAlready" })); }
            continue;
        }
        seen.insert(person_id.clone());
        let Ok(pid) = Uuid::parse_str(&person_id) else {
            skipped.push(json!({ "personId": person_id, "code": "validation.failed" }));
            continue;
        };
        match load_for_attendance(&auth, &scope, &user, &mut tx, pid).await {
            Ok(person) => match record_attendance(&mut tx, &actor, &person, pid, &course, &starts, ends.as_deref(), result, &loc, notes, &description, run_id, confirm_held).await {
                Ok((_, events)) => { recorded += 1; pending.extend(events); }
                Err(e) => skipped.push(json!({ "personId": person_id, "code": e.body.code })),
            },
            Err(e) => skipped.push(json!({ "personId": person_id, "code": e.body.code })),
        }
    }
    tx.commit().await?;
    publish_passed(&auth, pending).await;
    Ok(Json(json!({ "recorded": recorded, "skipped": skipped })))
}

#[derive(Debug, Deserialize, Default)]
pub struct RunsQuery { pub course: Option<String>, pub year: Option<String> }

/// Nest `runDtos`: nomination/attendance counts only for persons visible with `COURSES_PLAN`.
async fn run_dtos(pool: &PgPool, scope: &Scope<'_>, runs: &[sqlx::postgres::PgRow]) -> ApiResult<Vec<Value>> {
    if runs.is_empty() {
        return Ok(vec![]);
    }
    let ids: Vec<Uuid> = runs.iter().map(|r| r.get("id")).collect();
    let depts = scope.covered_departments(COURSES_PLAN);
    let (nominations, attendances) = match depts {
        None => {
            let nominations = sqlx::query(
                r#"select run_id from masterdata.course_nomination where run_id = any($1) and status = any($2)"#,
            )
            .bind(&ids)
            .bind(OPEN_NOMINATION)
            .fetch_all(pool)
            .await?;
            let attendances = sqlx::query(r#"select run_id from masterdata.course_attendance where run_id = any($1)"#)
                .bind(&ids)
                .fetch_all(pool)
                .await?;
            (nominations, attendances)
        }
        Some(dept_ids) => {
            let dept_uuids: Vec<Uuid> = dept_ids.iter().filter_map(|s| Uuid::parse_str(s).ok()).collect();
            let nominations = sqlx::query(
                r#"select n.run_id
                   from masterdata.course_nomination n
                   join masterdata.person p on p.id = n.person_id
                   where n.run_id = any($1) and n.status = any($2)
                     and (
                       exists (
                         select 1 from masterdata.membership m
                         where m.person_id = n.person_id
                           and m.department_id = any($3)
                           and m."from" <= current_date
                           and (m."to" is null or m."to" >= current_date)
                       )
                       or (
                         p.status = 'left'
                         and exists (
                           select 1 from masterdata.membership m
                           where m.person_id = n.person_id and m.department_id = any($3)
                         )
                       )
                     )"#,
            )
            .bind(&ids)
            .bind(OPEN_NOMINATION)
            .bind(&dept_uuids)
            .fetch_all(pool)
            .await?;
            let attendances = sqlx::query(
                r#"select a.run_id
                   from masterdata.course_attendance a
                   join masterdata.person p on p.id = a.person_id
                   where a.run_id = any($1)
                     and (
                       exists (
                         select 1 from masterdata.membership m
                         where m.person_id = a.person_id
                           and m.department_id = any($2)
                           and m."from" <= current_date
                           and (m."to" is null or m."to" >= current_date)
                       )
                       or (
                         p.status = 'left'
                         and exists (
                           select 1 from masterdata.membership m
                           where m.person_id = a.person_id and m.department_id = any($2)
                         )
                       )
                     )"#,
            )
            .bind(&ids)
            .bind(&dept_uuids)
            .fetch_all(pool)
            .await?;
            (nominations, attendances)
        }
    };
    Ok(runs
        .iter()
        .map(|r| {
            let rid: Uuid = r.get("id");
            json!({
                "id": rid.to_string(),
                "course": r.get::<String, _>("course_key"),
                "startsOn": r.get::<String, _>("starts_on"),
                "endsOn": r.get::<Option<String>, _>("ends_on"),
                "location": r.get::<String, _>("location"),
                "notes": r.get::<String, _>("notes"),
                "nominated": nominations.iter().filter(|n| n.get::<Option<Uuid>, _>("run_id") == Some(rid)).count(),
                "recorded": attendances.iter().filter(|a| a.get::<Option<Uuid>, _>("run_id") == Some(rid)).count(),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect())
}

const RUN_SELECT: &str = r#"select r.id, c.key as course_key, r.starts_on::text as starts_on, r.ends_on::text as ends_on,
       r.location, r.notes, r.version, r.course_id from masterdata.course_run r
       join masterdata.course c on c.id = r.course_id"#;

pub async fn list_runs(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Query(q): Query<RunsQuery>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, COURSES_PLAN).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut sql = format!("{RUN_SELECT} where 1=1");
    if q.course.is_some() { sql.push_str(" and c.key = $1"); }
    if q.year.as_deref().is_some_and(|y| y.len() == 4 && y.chars().all(|c| c.is_ascii_digit())) {
        sql.push_str(if q.course.is_some() { " and r.starts_on >= ($2||'-01-01')::date and r.starts_on <= ($2||'-12-31')::date" } else { " and r.starts_on >= ($1||'-01-01')::date and r.starts_on <= ($1||'-12-31')::date" });
    }
    sql.push_str(" order by r.starts_on desc");
    let rows = match (&q.course, &q.year) {
        (Some(c), Some(y)) if y.len() == 4 => sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(c).bind(y).fetch_all(&auth.db.pool).await?,
        (Some(c), _) => sqlx::query(sqlx::AssertSqlSafe(format!("{RUN_SELECT} where c.key = $1 order by r.starts_on desc"))).bind(c).fetch_all(&auth.db.pool).await?,
        (None, Some(y)) if y.len() == 4 => sqlx::query(sqlx::AssertSqlSafe(format!("{RUN_SELECT} where r.starts_on >= ($1||'-01-01')::date and r.starts_on <= ($1||'-12-31')::date order by r.starts_on desc"))).bind(y).fetch_all(&auth.db.pool).await?,
        _ => sqlx::query(sqlx::AssertSqlSafe(format!("{RUN_SELECT} order by r.starts_on desc"))).fetch_all(&auth.db.pool).await?,
    };
    Ok(Json(Value::Array(run_dtos(&auth.db.pool, &scope, &rows).await?)))
}

pub async fn create_run(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, COURSES_PLAN).await?;
    let mut f = open(&body)?;
    let course_key = f.string_raw("course");
    let starts_on = f.date("startsOn");
    let ends_on = f.opt_date("endsOn");
    let location = f.string("location", Some(""), false);
    let notes = f.text("notes", "");
    if starts_on.as_deref().is_some_and(|d| d < "1900-01-01") {
        f.fail("startsOn", "custom", "Before 1900");
    }
    if let (Some(a), Some(b)) = (starts_on.as_deref(), ends_on.as_deref()) {
        if b < a {
            f.fail("endsOn", "custom", "End before start");
        }
    }
    f.done()?;
    let starts_on = starts_on.expect("validated");
    let mut tx = auth.db.pool.begin().await?;
    let course = load_course_by_key(&mut tx, &course_key).await?;
    let course_id: Uuid = course.get("id");
    let id = Uuid::now_v7();
    sqlx::query(r#"insert into masterdata.course_run (id, course_id, starts_on, ends_on, location, notes, version) values ($1,$2,$3,$4,$5,$6,1)"#)
        .bind(id).bind(course_id).bind(day(&starts_on)).bind(ends_on.as_deref().and_then(day)).bind(&location).bind(&notes)
        .execute(&mut *tx).await?;
    record_created(&mut tx, &HistoryActor::from(&user), RUN_TABLE, id, Some(course_parent(course_id)), RUN_RENAMES).await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("{RUN_SELECT} where r.id=$1"))).bind(id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    Ok(Json(run_dtos(&auth.db.pool, &scope, &[row]).await?.into_iter().next().unwrap()))
}

pub async fn update_run(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<Uuid>, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, COURSES_PLAN).await?;
    let mut f = open(&body)?;
    let course_key = f.string_raw("course");
    let starts_on = f.date("startsOn");
    let ends_on = f.opt_date("endsOn");
    let location = f.string("location", Some(""), false);
    let notes = f.text("notes", "");
    f.done()?;
    let starts_on = starts_on.expect("validated");
    let mut tx = auth.db.pool.begin().await?;
    let run = sqlx::query(sqlx::AssertSqlSafe(format!("{RUN_SELECT} where r.id=$1"))).bind(id).fetch_optional(&mut *tx).await?.ok_or_else(not_found)?;
    if run.get::<String, _>("course_key") != course_key {
        return Err(bad_request("masterdata.nominationTargetImmutable", json!({})));
    }
    let moved = starts_on != run.get::<String, _>("starts_on") || ends_on != run.get::<Option<String>, _>("ends_on");
    if moved {
        let recorded: i64 = sqlx::query_scalar(r#"select count(*) from masterdata.course_attendance where run_id=$1"#).bind(id).fetch_one(&mut *tx).await?;
        if recorded > 0 { return Err(conflict("masterdata.courseRunHasResults", json!({ "count": recorded }))); }
    }
    let course_id: Uuid = run.get("course_id");
    let actor = HistoryActor::from(&user);
    let before = load_fields(&mut tx, RUN_TABLE, id, RUN_RENAMES, &[]).await?.unwrap_or_default();
    sqlx::query(r#"update masterdata.course_run set starts_on=$2, ends_on=$3, location=$4, notes=$5, version=version+1 where id=$1"#)
        .bind(id).bind(day(&starts_on)).bind(ends_on.as_deref().and_then(day)).bind(&location).bind(&notes)
        .execute(&mut *tx).await?;
    record_updated(&mut tx, &actor, RUN_TABLE, id, Some(course_parent(course_id)), &before, RUN_RENAMES).await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("{RUN_SELECT} where r.id=$1"))).bind(id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    Ok(Json(run_dtos(&auth.db.pool, &scope, &[row]).await?.into_iter().next().unwrap()))
}

pub async fn remove_run(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, COURSES_PLAN).await?;
    let mut tx = auth.db.pool.begin().await?;
    let run = sqlx::query(r#"select course_id from masterdata.course_run where id=$1"#)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    let course_id: Uuid = run.get("course_id");
    let recorded: i64 = sqlx::query_scalar(r#"select count(*) from masterdata.course_attendance where run_id=$1"#).bind(id).fetch_one(&mut *tx).await?;
    if recorded > 0 { return Err(conflict("masterdata.courseRunHasResults", json!({ "count": recorded }))); }
    let actor = HistoryActor::from(&user);
    let noms = sqlx::query(r#"select id, person_id from masterdata.course_nomination where run_id=$1"#)
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
    for n in noms {
        let nid: Uuid = n.get("id");
        let pid: Uuid = n.get("person_id");
        let before = load_fields(&mut tx, NOMINATION_TABLE, nid, NOMINATION_RENAMES, &[])
            .await?
            .unwrap_or_default();
        // Nest `removeRun` clears `run` on nominations and flushes → `@Version` bump.
        sqlx::query(r#"update masterdata.course_nomination set run_id=null, version=version+1 where id=$1"#)
            .bind(nid)
            .execute(&mut *tx)
            .await?;
        record_updated(&mut tx, &actor, NOMINATION_TABLE, nid, Some(person_parent(pid)), &before, NOMINATION_RENAMES)
            .await?;
    }
    record_deleted(&mut tx, &actor, RUN_TABLE, id, Some(course_parent(course_id))).await?;
    sqlx::query(r#"delete from masterdata.course_run where id=$1"#).bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize, Default)]
pub struct NominationsQuery { pub course: Option<String> }

const NOM_SELECT: &str = r#"select n.id, n.person_id, c.key as course_key, n.priority, n.desired_period, n.status,
       n.notes, n.run_id, n.created_at, n.version, n.course_id
       from masterdata.course_nomination n join masterdata.course c on c.id = n.course_id"#;

pub async fn list_nominations(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Query(q): Query<NominationsQuery>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, COURSES_PLAN).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let rows = if let Some(course) = &q.course {
        sqlx::query(sqlx::AssertSqlSafe(format!("{NOM_SELECT} where c.key=$1 order by n.priority, n.created_at"))).bind(course).fetch_all(&auth.db.pool).await?
    } else {
        sqlx::query(sqlx::AssertSqlSafe(format!("{NOM_SELECT} order by n.priority, n.created_at"))).fetch_all(&auth.db.pool).await?
    };
    let mut out = Vec::new();
    for r in rows {
        let pid: Uuid = r.get("person_id");
        let mut conn = auth.db.pool.acquire().await?;
        if load_person(&auth, &scope, &user, &mut conn, pid, COURSES_PLAN).await.is_ok() {
            out.push(nomination_json(&r));
        }
    }
    Ok(Json(Value::Array(out)))
}

async fn resolve_run(conn: &mut PgConnection, course_id: Uuid, run_id: Option<Uuid>) -> ApiResult<Option<Uuid>> {
    let Some(run_id) = run_id else { return Ok(None); };
    let ok: bool = sqlx::query_scalar(r#"select exists(select 1 from masterdata.course_run where id=$1 and course_id=$2)"#).bind(run_id).bind(course_id).fetch_one(conn).await?;
    if ok { Ok(Some(run_id)) } else { Err(bad_request("masterdata.unknownCourseRun", json!({}))) }
}

async fn eligibility(conn: &mut PgConnection, course: &sqlx::postgres::PgRow, person_id: Uuid, status: &str, birth: Option<&str>) -> ApiResult<Option<&'static str>> {
    let allowed: Vec<String> = course.get::<Value, _>("allowed_statuses").as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_else(|| vec!["probation".into(), "active".into()]);
    let allowed = if allowed.is_empty() { vec!["probation".into(), "active".into()] } else { allowed };
    if !allowed.iter().any(|s| s == status) { return Ok(Some("masterdata.statusNotAllowedForCourse")); }
    let course_id: Uuid = course.get("id");
    let key: String = course.get("key");
    let describe: bool = course.get("describe");
    let grants: Vec<String> = course.get::<Value, _>("grants_qualifications").as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let passed: bool = sqlx::query_scalar(r#"select exists(select 1 from masterdata.course_attendance where person_id=$1 and course_id=$2 and result='passed')"#)
        .bind(person_id).bind(course_id).fetch_one(&mut *conn).await?;
    let valid: HashSet<String> = sqlx::query_scalar(
        r#"select qualification from masterdata.person_qualification
           where person_id=$1 and (valid_until is null or valid_until::text >= current_date::text)"#,
    ).bind(person_id).fetch_all(&mut *conn).await?.into_iter().collect();
    let held = !describe && (passed || (!grants.is_empty() && grants.iter().all(|g| valid.contains(g))));
    if held { return Ok(Some("masterdata.courseHeldAlready")); }
    let prereq: Vec<String> = course.get::<Value, _>("prerequisites").as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    for pre in &prereq {
        let pre_row = sqlx::query(r#"select key, grants_qualifications from masterdata.course where key=$1"#).bind(pre).fetch_optional(&mut *conn).await?;
        let Some(pre_row) = pre_row else { return Ok(Some("masterdata.courseConditionsNotMet")); };
        let pre_passed: bool = sqlx::query_scalar(
            r#"select exists(select 1 from masterdata.course_attendance a join masterdata.course c on c.id=a.course_id
               where a.person_id=$1 and c.key=$2 and a.result='passed')"#,
        ).bind(person_id).bind(pre).fetch_one(&mut *conn).await?;
        let pre_grants: Vec<String> = pre_row.get::<Value, _>("grants_qualifications").as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
        if !(pre_passed || (!pre_grants.is_empty() && pre_grants.iter().all(|g| valid.contains(g)))) {
            return Ok(Some("masterdata.courseConditionsNotMet"));
        }
    }
    let required: Vec<String> = course.get::<Value, _>("required_qualifications").as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    if required.iter().any(|q| !valid.contains(q)) { return Ok(Some("masterdata.courseConditionsNotMet")); }
    if let (Some(min), Some(birth)) = (course.get::<Option<i32>, _>("minimum_age"), birth) {
        if age_on(birth, &berlin_today()) < min { return Ok(Some("masterdata.courseConditionsNotMet")); }
    }
    let _ = key;
    Ok(None)
}

pub async fn nominate(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, COURSES_PLAN).await?;
    let mut f = open(&body)?;
    let person_id = f.uuid("personId");
    let course_key = f.string_raw("course");
    let priority = f.int("priority", 2, 1, 3);
    let desired_period = f.string("desiredPeriod", Some(""), false);
    let status = f.choice("status", &["nominated", "registered", "confirmed", "rejected", "completed", "failed"], Some("nominated"));
    let notes = f.text("notes", "");
    let run_id = f.opt_uuid("runId");
    f.done()?;
    let person_id = person_id.expect("validated");
    if CLOSED_BY_ATTENDANCE.contains(&status.as_str()) {
        return Err(bad_request("masterdata.nominationStatusByAttendance", json!({})));
    }
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let person = load_person(&auth, &scope, &user, &mut tx, person_id, COURSES_PLAN).await?;
    let course = load_course_by_key(&mut tx, &course_key).await?;
    let open: bool = sqlx::query_scalar(
        r#"select exists(select 1 from masterdata.course_nomination where person_id=$1 and course_id=$2 and status = any($3))"#,
    ).bind(person_id).bind(course.get::<Uuid, _>("id")).bind(OPEN_NOMINATION).fetch_one(&mut *tx).await?;
    if let Some(code) = eligibility(&mut tx, &course, person_id, &person.status, person.birth_date.as_deref()).await? {
        return Err(bad_request(code, json!({})));
    }
    if open { return Err(conflict("masterdata.alreadyNominated", json!({}))); }
    let run = resolve_run(&mut tx, course.get("id"), run_id).await?;
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into masterdata.course_nomination
           (id, person_id, course_id, priority, desired_period, status, notes, run_id, attendance_id, created_at, version)
           values ($1,$2,$3,$4,$5,$6,$7,$8,null,now(),1)"#,
    )
    .bind(id).bind(person_id).bind(course.get::<Uuid, _>("id")).bind(priority).bind(&desired_period).bind(&status).bind(&notes).bind(run)
    .execute(&mut *tx).await?;
    record_created(
        &mut tx,
        &HistoryActor::from(&user),
        NOMINATION_TABLE,
        id,
        Some(person_parent(person_id)),
        NOMINATION_RENAMES,
    )
    .await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("{NOM_SELECT} where n.id=$1"))).bind(id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(nomination_json(&row)))
}

pub async fn nominate_bulk(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, COURSES_PLAN).await?;
    let mut f = open(&body)?;
    let course_key = f.string_raw("course");
    let person_ids = f.uuid_array("personIds", 500);
    let priority = f.int("priority", 2, 1, 3);
    let desired_period = f.string("desiredPeriod", Some(""), false);
    let run_id = f.opt_uuid("runId");
    let status = f.choice("status", OPEN_NOMINATION, Some("nominated"));
    f.done()?;
    if person_ids.is_empty() { return Err(bad_request("validation.failed", json!({}))); }
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let course = load_course_by_key(&mut tx, &course_key).await?;
    let run = resolve_run(&mut tx, course.get("id"), run_id).await?;
    let open: HashSet<Uuid> = sqlx::query_scalar(
        r#"select person_id from masterdata.course_nomination where course_id=$1 and person_id = any($2) and status = any($3)"#,
    ).bind(course.get::<Uuid, _>("id")).bind(&person_ids).bind(OPEN_NOMINATION).fetch_all(&mut *tx).await?.into_iter().collect();
    let actor = HistoryActor::from(&user);
    let mut skipped = Vec::new();
    let mut created = 0i32;
    let mut seen = HashSet::new();
    for pid in person_ids {
        if !seen.insert(pid) { continue; }
        if open.contains(&pid) {
            skipped.push(json!({ "personId": pid.to_string(), "code": "masterdata.alreadyNominated" }));
            continue;
        }
        let person = match load_person(&auth, &scope, &user, &mut tx, pid, COURSES_PLAN).await {
            Ok(p) => p,
            Err(e) => { skipped.push(json!({ "personId": pid.to_string(), "code": e.body.code })); continue; }
        };
        if let Some(code) = eligibility(&mut tx, &course, pid, &person.status, person.birth_date.as_deref()).await? {
            skipped.push(json!({ "personId": pid.to_string(), "code": code }));
            continue;
        }
        let nid = Uuid::now_v7();
        sqlx::query(
            r#"insert into masterdata.course_nomination
               (id, person_id, course_id, priority, desired_period, status, notes, run_id, attendance_id, created_at, version)
               values ($1,$2,$3,$4,$5,$6,'',$7,null,now(),1)"#,
        )
        .bind(nid).bind(pid).bind(course.get::<Uuid, _>("id")).bind(priority).bind(&desired_period).bind(&status).bind(run)
        .execute(&mut *tx).await?;
        record_created(&mut tx, &actor, NOMINATION_TABLE, nid, Some(person_parent(pid)), NOMINATION_RENAMES).await?;
        created += 1;
    }
    tx.commit().await?;
    Ok(Json(json!({ "created": created, "skipped": skipped })))
}

async fn assert_status_change(conn: &mut PgConnection, nomination_id: Uuid, person_id: Uuid, course_id: Uuid, current: &str, next: &str) -> ApiResult<()> {
    if next == current { return Ok(()); }
    if CLOSED_BY_ATTENDANCE.contains(&next) || CLOSED_BY_ATTENDANCE.contains(&current) {
        return Err(bad_request("masterdata.nominationStatusByAttendance", json!({})));
    }
    let opening = OPEN_NOMINATION.contains(&next) && !OPEN_NOMINATION.contains(&current);
    if opening {
        let other: bool = sqlx::query_scalar(
            r#"select exists(select 1 from masterdata.course_nomination
               where id <> $1 and person_id=$2 and course_id=$3 and status = any($4))"#,
        ).bind(nomination_id).bind(person_id).bind(course_id).bind(OPEN_NOMINATION).fetch_one(conn).await?;
        if other { return Err(conflict("masterdata.alreadyNominated", json!({}))); }
    }
    Ok(())
}

pub async fn update_nomination(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<Uuid>, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, COURSES_PLAN).await?;
    let mut f = open(&body)?;
    let person_id = f.uuid("personId");
    let course_key = f.string_raw("course");
    let priority = f.int("priority", 2, 1, 3);
    let desired_period = f.string("desiredPeriod", Some(""), false);
    let status = f.choice("status", &["nominated", "registered", "confirmed", "rejected", "completed", "failed"], None);
    let notes = f.text("notes", "");
    let run_id = f.opt_uuid("runId");
    f.done()?;
    let person_id = person_id.expect("validated");
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let nomination = sqlx::query(sqlx::AssertSqlSafe(format!("{NOM_SELECT} where n.id=$1"))).bind(id).fetch_optional(&mut *tx).await?.ok_or_else(not_found)?;
    let _ = load_person(&auth, &scope, &user, &mut tx, nomination.get("person_id"), COURSES_PLAN).await?;
    if nomination.get::<Uuid, _>("person_id") != person_id || nomination.get::<String, _>("course_key") != course_key {
        return Err(bad_request("masterdata.nominationTargetImmutable", json!({})));
    }
    assert_status_change(&mut tx, id, person_id, nomination.get("course_id"), &nomination.get::<String, _>("status"), &status).await?;
    let run = resolve_run(&mut tx, nomination.get("course_id"), run_id).await?;
    let actor = HistoryActor::from(&user);
    let before = load_fields(&mut tx, NOMINATION_TABLE, id, NOMINATION_RENAMES, &[]).await?.unwrap_or_default();
    sqlx::query(r#"update masterdata.course_nomination set priority=$2, desired_period=$3, status=$4, notes=$5, run_id=$6, version=version+1 where id=$1"#)
        .bind(id).bind(priority).bind(&desired_period).bind(&status).bind(&notes).bind(run)
        .execute(&mut *tx).await?;
    record_updated(&mut tx, &actor, NOMINATION_TABLE, id, Some(person_parent(person_id)), &before, NOMINATION_RENAMES).await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("{NOM_SELECT} where n.id=$1"))).bind(id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(nomination_json(&row)))
}

pub async fn update_nominations_bulk(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, COURSES_PLAN).await?;
    let mut f = open(&body)?;
    let nomination_ids = f.uuid_array("nominationIds", 500);
    let has_status = f.has_key("status");
    let status = if has_status { Some(f.choice("status", &["nominated", "registered", "confirmed", "rejected"], None)) } else { None };
    let has_run = f.has_key("runId");
    let run_id = if has_run { Some(f.opt_uuid("runId")) } else { None };
    f.done()?;
    if !has_status && !has_run { return Err(bad_request("validation.failed", json!({}))); }
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut updated = 0i32;
    let mut skipped = Vec::new();
    let mut seen = HashSet::new();
    for nid in nomination_ids {
        if !seen.insert(nid) { continue; }
        let mut tx = auth.db.pool.begin().await?;
        let result = async {
            let nomination = sqlx::query(sqlx::AssertSqlSafe(format!("{NOM_SELECT} where n.id=$1"))).bind(nid).fetch_optional(&mut *tx).await?.ok_or_else(|| bad_request("masterdata.unknownNomination", json!({})))?;
            let pid: Uuid = nomination.get("person_id");
            load_person(&auth, &scope, &user, &mut tx, pid, COURSES_PLAN).await?;
            let current: String = nomination.get("status");
            if CLOSED_BY_ATTENDANCE.contains(&current.as_str()) {
                return Err(bad_request("masterdata.nominationStatusByAttendance", json!({})));
            }
            let next_status = status.clone().unwrap_or_else(|| current.clone());
            if has_status {
                assert_status_change(&mut tx, nid, pid, nomination.get("course_id"), &current, &next_status).await?;
            }
            let run = if let Some(r) = run_id { resolve_run(&mut tx, nomination.get("course_id"), r).await? } else { nomination.get("run_id") };
            let actor = HistoryActor::from(&user);
            let before = load_fields(&mut tx, NOMINATION_TABLE, nid, NOMINATION_RENAMES, &[]).await?.unwrap_or_default();
            sqlx::query(r#"update masterdata.course_nomination set status=$2, run_id=$3, version=version+1 where id=$1"#)
                .bind(nid).bind(&next_status).bind(run).execute(&mut *tx).await?;
            record_updated(&mut tx, &actor, NOMINATION_TABLE, nid, Some(person_parent(pid)), &before, NOMINATION_RENAMES).await?;
            tx.commit().await?;
            Ok::<_, forga_core::error::ForgaError>(())
        }.await;
        match result {
            Ok(()) => updated += 1,
            Err(e) => skipped.push(json!({ "nominationId": nid.to_string(), "code": e.body.code })),
        }
    }
    Ok(Json(json!({ "updated": updated, "skipped": skipped })))
}

pub async fn remove_nomination(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, COURSES_PLAN).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let nomination = sqlx::query(r#"select person_id from masterdata.course_nomination where id=$1"#).bind(id).fetch_optional(&mut *tx).await?.ok_or_else(not_found)?;
    let person_id: Uuid = nomination.get("person_id");
    load_person(&auth, &scope, &user, &mut tx, person_id, COURSES_PLAN).await?;
    record_deleted(&mut tx, &HistoryActor::from(&user), NOMINATION_TABLE, id, Some(person_parent(person_id))).await?;
    sqlx::query(r#"delete from masterdata.course_nomination where id=$1"#).bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Nest `PersonsService.summary`: personnel number, current rank, primary and current departments and the qualifications
/// valid today, for every person of `rows` (`masterdata.person` rows with `personnel_number`).
async fn summaries(pool: &PgPool, rows: &[&sqlx::postgres::PgRow]) -> ApiResult<HashMap<Uuid, Value>> {
    let ids: Vec<Uuid> = rows.iter().map(|p| p.get("id")).collect();
    let today = berlin_today();
    let memberships = sqlx::query(
        r#"select person_id, department_id, "primary" from masterdata.membership
           where person_id = any($1) and "from"::text <= $2 and ("to" is null or "to"::text >= $2) order by "from""#,
    )
    .bind(&ids)
    .bind(&today)
    .fetch_all(pool)
    .await?;
    let ranks = sqlx::query(
        "select person_id, rank from masterdata.rank_assignment where person_id = any($1) and since::text <= $2 order by since desc, id asc",
    )
    .bind(&ids)
    .bind(&today)
    .fetch_all(pool)
    .await?;
    let quals = sqlx::query(
        r#"select person_id, qualification from masterdata.person_qualification
           where person_id = any($1) and acquired_on::text <= $2 and (valid_until is null or valid_until::text >= $2)"#,
    )
    .bind(&ids)
    .bind(&today)
    .fetch_all(pool)
    .await?;
    let mut departments: HashMap<Uuid, Vec<(Uuid, bool)>> = HashMap::new();
    for m in &memberships {
        departments.entry(m.get("person_id")).or_default().push((m.get("department_id"), m.get("primary")));
    }
    let mut rank_of: HashMap<Uuid, String> = HashMap::new();
    for r in &ranks {
        rank_of.entry(r.get("person_id")).or_insert_with(|| r.get("rank"));
    }
    let mut held: HashMap<Uuid, std::collections::BTreeSet<String>> = HashMap::new();
    for q in &quals {
        held.entry(q.get("person_id")).or_default().insert(q.get("qualification"));
    }
    Ok(rows
        .iter()
        .map(|p| {
            let id: Uuid = p.get("id");
            let own = departments.get(&id).cloned().unwrap_or_default();
            let primary = own.iter().find(|(_, primary)| *primary).or_else(|| own.first()).map(|(d, _)| d.to_string());
            let mut department_ids: Vec<String> = Vec::new();
            for (d, _) in &own {
                if !department_ids.contains(&d.to_string()) {
                    department_ids.push(d.to_string());
                }
            }
            (
                id,
                json!({
                    "id": id.to_string(),
                    "personnelNumber": p.get::<Option<String>, _>("personnel_number"),
                    "firstName": p.get::<String, _>("first_name"),
                    "lastName": p.get::<String, _>("last_name"),
                    "status": p.get::<String, _>("status"),
                    "rank": rank_of.get(&id),
                    "primaryDepartmentId": primary,
                    "departmentIds": department_ids,
                    "qualifications": held.get(&id).map(|q| q.iter().cloned().collect::<Vec<_>>()).unwrap_or_default(),
                    "phoneMobile": p.get::<String, _>("phone_mobile"),
                    "email": p.get::<String, _>("email"),
                }),
            )
        })
        .collect())
}

pub async fn planning(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(course_key): Path<String>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, COURSES_PLAN).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let course = load_course_by_key(&mut conn, &course_key).await?;
    let persons = sqlx::query(
        r#"select id, first_name, last_name, status, phone_mobile, email, personnel_number, birth_date::text as birth_date
           from masterdata.person where status <> 'left' order by last_name, first_name"#,
    ).fetch_all(&auth.db.pool).await?;
    let mut visible = Vec::new();
    for p in &persons {
        let id: Uuid = p.get("id");
        let mut c = auth.db.pool.acquire().await?;
        if load_person(&auth, &scope, &user, &mut c, id, COURSES_PLAN).await.is_ok() {
            visible.push(p);
        }
    }
    let person_ids: Vec<Uuid> = visible.iter().map(|p| p.get("id")).collect();
    let nominations = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{NOM_SELECT} where n.course_id=$1 and n.status = any($2) and n.person_id = any($3) order by n.priority, n.created_at"
    ))).bind(course.get::<Uuid, _>("id")).bind(OPEN_NOMINATION).bind(&person_ids).fetch_all(&auth.db.pool).await?;
    let runs = sqlx::query(sqlx::AssertSqlSafe(format!("{RUN_SELECT} where r.course_id=$1 order by r.starts_on desc limit 20")))
        .bind(course.get::<Uuid, _>("id")).fetch_all(&auth.db.pool).await?;
    let nominated: HashSet<Uuid> = nominations.iter().map(|n| n.get("person_id")).collect();
    let summary = summaries(&auth.db.pool, &visible).await?;
    let dto = course_json(&course);
    let allowed: Vec<String> = dto.get("allowedStatuses").and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let mut nomination_rows = Vec::new();
    for n in &nominations {
        let pid: Uuid = n.get("person_id");
        let p = visible.iter().find(|x| x.get::<Uuid, _>("id") == pid).unwrap();
        let mut c = auth.db.pool.acquire().await?;
        let problem = eligibility(
            &mut c,
            &course,
            pid,
            &p.get::<String, _>("status"),
            p.get::<Option<String>, _>("birth_date").as_deref(),
        )
        .await?;
        nomination_rows.push(json!({
            "nomination": nomination_json(n),
            "person": summary.get(&pid).cloned().unwrap_or(Value::Null),
            "prerequisitesMet": problem.is_none(),
        }));
    }
    let mut candidates = Vec::new();
    for p in &visible {
        let id: Uuid = p.get("id");
        let status: String = p.get("status");
        if !allowed.contains(&status) || nominated.contains(&id) { continue; }
        let mut c = auth.db.pool.acquire().await?;
        let problem = eligibility(
            &mut c,
            &course,
            id,
            &status,
            p.get::<Option<String>, _>("birth_date").as_deref(),
        )
        .await?;
        // Nest candidates: meets conditions AND not held. eligibility returns held/conditions codes.
        if problem.is_none() {
            candidates.push(summary.get(&id).cloned().unwrap_or(Value::Null));
        }
    }
    Ok(Json(json!({
        "course": dto,
        "nominations": nomination_rows,
        "candidates": candidates,
        "runs": run_dtos(&auth.db.pool, &scope, &runs).await?,
    })))
}

pub async fn needs(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, COURSES_PLAN).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let departments = match scope.grant(COURSES_PLAN) {
        Some(forga_core::access::Grant::Brigade) => {
            sqlx::query(r#"select id from masterdata.department order by name"#).fetch_all(&auth.db.pool).await?
        }
        Some(forga_core::access::Grant::Departments(ids)) => {
            let dept_ids: Vec<Uuid> = ids.iter().filter_map(|s| Uuid::parse_str(s).ok()).collect();
            sqlx::query(r#"select id from masterdata.department where id = any($1) order by name"#).bind(&dept_ids).fetch_all(&auth.db.pool).await?
        }
        None => vec![],
    };
    let courses = sqlx::query(sqlx::AssertSqlSafe(format!("{COURSE_SELECT} where active order by sort_order, key"))).fetch_all(&auth.db.pool).await?;
    let persons = sqlx::query(r#"select id, status from masterdata.person where status <> 'left'"#).fetch_all(&auth.db.pool).await?;
    let mut visible_persons = Vec::new();
    for p in persons {
        let id: Uuid = p.get("id");
        let mut conn = auth.db.pool.acquire().await?;
        if load_person(&auth, &scope, &user, &mut conn, id, COURSES_PLAN).await.is_ok() {
            visible_persons.push(p);
        }
    }
    let person_ids: Vec<Uuid> = visible_persons.iter().map(|p| p.get("id")).collect();
    let memberships = sqlx::query(
        r#"select person_id, department_id from masterdata.membership
           where person_id = any($1) and "from" <= current_date and ("to" is null or "to" >= current_date)"#,
    ).bind(&person_ids).fetch_all(&auth.db.pool).await?;
    let mut by_person: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for m in memberships {
        by_person.entry(m.get("person_id")).or_default().push(m.get("department_id"));
    }
    let nominations = sqlx::query(
        r#"select person_id, course_id from masterdata.course_nomination where status = any($1) and person_id = any($2)"#,
    ).bind(OPEN_NOMINATION).bind(&person_ids).fetch_all(&auth.db.pool).await?;
    let passed = sqlx::query(
        r#"select a.person_id, a.course_id from masterdata.course_attendance a where a.result='passed' and a.person_id = any($1)"#,
    ).bind(&person_ids).fetch_all(&auth.db.pool).await?;
    let quals = sqlx::query(
        r#"select person_id, qualification from masterdata.person_qualification
           where person_id = any($1) and (valid_until is null or valid_until >= current_date)"#,
    ).bind(&person_ids).fetch_all(&auth.db.pool).await?;
    let mut qual_map: HashMap<Uuid, HashSet<String>> = HashMap::new();
    for q in quals { qual_map.entry(q.get("person_id")).or_default().insert(q.get("qualification")); }
    let mut passed_map: HashMap<Uuid, HashSet<Uuid>> = HashMap::new();
    for a in passed { passed_map.entry(a.get("person_id")).or_default().insert(a.get("course_id")); }
    let mut rows = Vec::new();
    for course in courses.iter().filter(|c| !c.get::<bool, _>("describe")) {
        let course_id: Uuid = course.get("id");
        let key: String = course.get("key");
        let grants: Vec<String> = course.get::<Value, _>("grants_qualifications").as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
        let allowed: Vec<String> = {
            let a: Value = course.get("allowed_statuses");
            let v = if a.as_array().map(|x| x.is_empty()).unwrap_or(true) { json!(["probation","active"]) } else { a };
            v.as_array().unwrap().iter().filter_map(|x| x.as_str().map(str::to_string)).collect()
        };
        let targets: Value = course.get("targets");
        for dept in &departments {
            let dept_id: Uuid = dept.get("id");
            let members: Vec<&sqlx::postgres::PgRow> = visible_persons.iter().filter(|p| {
                let id: Uuid = p.get("id");
                let status: String = p.get("status");
                allowed.contains(&status) && by_person.get(&id).map(|d| d.contains(&dept_id)).unwrap_or(false)
            }).collect();
            let target = targets.get(dept_id.to_string()).and_then(Value::as_i64);
            if members.is_empty() && target.is_none() { continue; }
            let have = members.iter().filter(|p| {
                let id: Uuid = p.get("id");
                passed_map.get(&id).map(|s| s.contains(&course_id)).unwrap_or(false)
                    || (!grants.is_empty() && grants.iter().all(|g| qual_map.get(&id).map(|q| q.contains(g)).unwrap_or(false)))
            }).count();
            let nominated = nominations.iter().filter(|n| {
                n.get::<Uuid, _>("course_id") == course_id && members.iter().any(|p| p.get::<Uuid, _>("id") == n.get::<Uuid, _>("person_id"))
            }).count();
            rows.push(json!({
                "course": key,
                "departmentId": dept_id.to_string(),
                "have": have,
                "target": target,
                "nominated": nominated,
            }));
        }
    }
    Ok(Json(Value::Array(rows)))
}
