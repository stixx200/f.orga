//! Training write routes (Nest `SessionsController` / `SessionsService`): session types, sessions (create, series,
//! copy, update, delete), attendance, close / reopen / republish (publishing `training.session.closed` /
//! `.reopened`), and discarding an unconfirmed QR check-in.
//!
//! Every change runs in one transaction and writes `core.history` entries for the historized entities (session type,
//! session, attendance with the session as parent) with `forga_core::history`.
//!
//! QR check-in, participation, calendar feed and "My area" live in sibling modules (`check_in`, `participation`,
//! `feed`, `self_me`).

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, Offset, SecondsFormat, TimeZone, Timelike, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::access::{assert_version, can_in, forbidden, is_brigade};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor, HistoryEntry, HistoryParent};
use forga_core::validate::{check_date, check_key, invalid, parse_body};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::events::{self, ClosedAttendance};

const READ: &str = "training.read";
const PLAN: &str = "training.plan";
const ATTENDANCE: &str = "training.attendance";
const CLOSE: &str = "training.close";
const SETTINGS: &str = "training.settings.manage";

const SESSION_TYPE: &str = "training.session_type";
const SESSION: &str = "training.session";
const ATTENDANCE_ENTITY: &str = "training.attendance";

/// Nest `ATTENDANCE_TOLERANCE_MINUTES`: attendance may start and end this much outside the session.
const ATTENDANCE_TOLERANCE_MINUTES: i64 = 120;

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/training/types", post(create_type))
        .route("/api/training/types/templates/bw", post(apply_template))
        .route("/api/training/types/{id}", put(update_type))
        .route("/api/training/sessions", post(create_session))
        .route("/api/training/sessions/series", post(create_series))
        .route("/api/training/sessions/copy", post(copy_sessions))
        .route("/api/training/sessions/republish", post(republish))
        .route(
            "/api/training/sessions/{id}",
            axum::routing::get(session_detail).put(update_session).delete(remove_session),
        )
        .route("/api/training/sessions/{id}/attendance", put(set_attendance))
        .route("/api/training/sessions/{id}/close", post(close_session))
        .route("/api/training/sessions/{id}/reopen", post(reopen_session))
        .route(
            "/api/training/sessions/{id}/check-ins/{person_id}/discard",
            post(discard_check_in),
        )
        .with_state(auth)
}

// ----- helpers -----

type Reply = ApiResult<(StatusCode, Json<Value>)>;

fn reply(status: StatusCode, value: Value) -> Reply {
    Ok((status, Json(value)))
}

fn bad(code: &str, params: Value) -> ForgaError {
    ForgaError::bad_request(code).with_params(params)
}

fn conflict(code: &str, params: Value) -> ForgaError {
    ForgaError::conflict(code).with_params(params)
}

/// CSRF, session and the permission held anywhere (Nest `@RequirePermissions`).
async fn authorize(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap, permission: &str) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    require_permission(auth, &user, permission).await?;
    Ok(user)
}

/// CSRF and session only (the detail route checks per department like the Nest service).
async fn session_only(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    require_user(auth, jar, headers).await
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn iso_opt(at: Option<DateTime<Utc>>) -> Value {
    at.map_or(Value::Null, |t| json!(iso(t)))
}

fn min_len(path: &str, what: &str) -> ForgaError {
    invalid(path, &format!("Too small: expected {what} to have >=1 {}", if what == "string" { "characters" } else { "items" }))
}

/// `z.uuid()`: the canonical 36-character form.
fn check_uuid(path: &str, value: &str) -> ApiResult<()> {
    if value.len() == 36 && Uuid::parse_str(value).is_ok() {
        Ok(())
    } else {
        Err(invalid(path, "Invalid UUID"))
    }
}

/// `z.iso.datetime({ offset: true })`.
fn parse_instant(path: &str, value: &str) -> ApiResult<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| invalid(path, "Invalid ISO datetime"))
}

fn parse_id(id: &str) -> ApiResult<Uuid> {
    Uuid::parse_str(id).map_err(|_| ForgaError::not_found())
}

fn can_any(user: &AuthedUser, permission: &str, department_ids: &[String]) -> bool {
    department_ids.iter().any(|d| can_in(user, permission, d))
}

// ----- Berlin time (Nest `berlinTime`, `berlinDayStart`, `addBerlinDays`) -----

/// A local Berlin time as an instant; the offset is the one valid at the local time read as UTC (like Nest).
fn berlin_time(local: NaiveDateTime) -> DateTime<Utc> {
    let offset = Berlin.offset_from_utc_datetime(&local).fix().local_minus_utc();
    Utc.from_utc_datetime(&(local - Duration::seconds(i64::from(offset))))
}

fn parse_day(path: &str, date: &str) -> ApiResult<NaiveDate> {
    check_date(path, date)?;
    NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| invalid(path, "Invalid ISO date"))
}

fn day_start(day: NaiveDate) -> DateTime<Utc> {
    berlin_time(day.and_hms_opt(0, 0, 0).expect("midnight exists"))
}

/// Start of the following day: the exclusive end of `day`.
fn day_after(day: NaiveDate) -> DateTime<Utc> {
    day_start(day + Duration::days(1))
}

/// The same wall-clock time `days` later, also after a daylight saving change.
fn add_berlin_days(instant: DateTime<Utc>, days: i64) -> DateTime<Utc> {
    let local = instant.with_timezone(&Berlin).naive_local();
    let seconds_only = local.with_nanosecond(0).unwrap_or(local);
    let moved = (seconds_only.date() + Duration::days(days)).and_time(seconds_only.time());
    berlin_time(moved) + Duration::milliseconds(i64::from(instant.timestamp_subsec_millis()))
}

// ----- session types -----

const CATEGORIES: &[&str] = &["training", "special-service", "other"];
const COMPENSATIONS: &[&str] = &["training", "special-service", "fire-watch", "none"];
const RECORDS: &[&str] = &["stress-exercise", "training-track", "briefing", "exercise-under-ba", "chemical-suit-exercise"];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TypeBody {
    key: String,
    name: Value,
    category: Option<String>,
    counts_for_participation: Option<bool>,
    compensation: Option<String>,
    record: Option<String>,
    active: Option<bool>,
    sort_order: Option<i64>,
}

/// `SessionTypeInput` after parsing (defaults applied).
struct TypeFields {
    key: String,
    name: Value,
    category: String,
    counts_for_participation: bool,
    compensation: String,
    record: Option<String>,
    active: bool,
    sort_order: i32,
}

fn one_of(path: &str, value: String, options: &[&str]) -> ApiResult<String> {
    if options.contains(&value.as_str()) {
        Ok(value)
    } else {
        let list = options.iter().map(|o| format!("\"{o}\"")).collect::<Vec<_>>().join("|");
        Err(invalid(path, &format!("Invalid option: expected one of {list}")))
    }
}

fn type_fields(body: TypeBody) -> ApiResult<TypeFields> {
    check_key("key", &body.key)?;
    let part = |lang: &str| -> ApiResult<String> {
        match body.name.as_object().and_then(|n| n.get(lang)).and_then(Value::as_str) {
            Some(v) if !v.is_empty() => Ok(v.to_string()),
            _ => Err(invalid(&format!("name.{lang}"), "Too small: expected string to have >=1 characters")),
        }
    };
    let name = json!({ "de": part("de")?, "en": part("en")? });
    let category = one_of("category", body.category.unwrap_or_else(|| "training".into()), CATEGORIES)?;
    let compensation = one_of("compensation", body.compensation.unwrap_or_else(|| "training".into()), COMPENSATIONS)?;
    let record = body.record.map(|r| one_of("record", r, RECORDS)).transpose()?;
    let sort_order = i32::try_from(body.sort_order.unwrap_or(0)).map_err(|_| invalid("sortOrder", "Invalid integer"))?;
    Ok(TypeFields {
        key: body.key,
        name,
        category,
        counts_for_participation: body.counts_for_participation.unwrap_or(true),
        compensation,
        record,
        active: body.active.unwrap_or(true),
        sort_order,
    })
}

async fn type_dto(conn: &mut PgConnection, id: Uuid) -> ApiResult<Value> {
    let r = sqlx::query(
        r#"select id, key, name, category, counts_for_participation, compensation, record, active, sort_order, version
           from training.session_type where id = $1"#,
    )
    .bind(id)
    .fetch_optional(conn)
    .await?
    .ok_or_else(ForgaError::not_found)?;
    Ok(json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "key": r.get::<String, _>("key"),
        "name": r.get::<Value, _>("name"),
        "category": r.get::<String, _>("category"),
        "countsForParticipation": r.get::<bool, _>("counts_for_participation"),
        "compensation": r.get::<String, _>("compensation"),
        "record": r.get::<Option<String>, _>("record"),
        "active": r.get::<bool, _>("active"),
        "sortOrder": r.get::<i32, _>("sort_order"),
        "version": r.get::<i32, _>("version"),
    }))
}

async fn insert_type(conn: &mut PgConnection, actor: &HistoryActor, f: &TypeFields) -> ApiResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into training.session_type
           (id, key, name, category, counts_for_participation, compensation, record, active, sort_order)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9)"#,
    )
    .bind(id)
    .bind(&f.key)
    .bind(&f.name)
    .bind(&f.category)
    .bind(f.counts_for_participation)
    .bind(&f.compensation)
    .bind(&f.record)
    .bind(f.active)
    .bind(f.sort_order)
    .execute(&mut *conn)
    .await?;
    history::record_created(conn, actor, SESSION_TYPE, id, None, &[]).await?;
    Ok(id)
}

async fn create_type(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, SETTINGS).await?;
    let fields = type_fields(parse_body(body)?)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    // A duplicate key hits the unique constraint (Nest answers with its generic server error then).
    let id = insert_type(&mut tx, &actor, &fields).await?;
    let dto = type_dto(&mut tx, id).await?;
    tx.commit().await?;
    reply(StatusCode::CREATED, dto)
}

async fn update_type(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, SETTINGS).await?;
    let fields = type_fields(parse_body(body)?)?;
    let id = parse_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let locked: Option<Uuid> = sqlx::query_scalar("select id from training.session_type where id = $1 for update")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    if locked.is_none() {
        return Err(ForgaError::not_found());
    }
    let before = history::load_fields(&mut tx, SESSION_TYPE, id, &[], &[]).await?.unwrap_or_default();
    // The key never changes (Nest drops it before `assign`).
    sqlx::query(
        r#"update training.session_type set name = $2, category = $3, counts_for_participation = $4,
               compensation = $5, record = $6, active = $7, sort_order = $8
           where id = $1"#,
    )
    .bind(id)
    .bind(&fields.name)
    .bind(&fields.category)
    .bind(fields.counts_for_participation)
    .bind(&fields.compensation)
    .bind(&fields.record)
    .bind(fields.active)
    .bind(fields.sort_order)
    .execute(&mut *tx)
    .await?;
    if history::record_updated(&mut tx, &actor, SESSION_TYPE, id, None, &before, &[]).await? {
        history::bump_version(&mut tx, SESSION_TYPE, id).await?;
    }
    let dto = type_dto(&mut tx, id).await?;
    tx.commit().await?;
    reply(StatusCode::OK, dto)
}

/// Key, de, en, category, compensation, counts for participation, record, sort order (Nest `SESSION_TYPE_TEMPLATE`).
type TemplateRow = (&'static str, &'static str, &'static str, &'static str, &'static str, bool, Option<&'static str>, i32);

const SPECIAL: (&str, &str, bool) = ("special-service", "special-service", false);

const SESSION_TYPE_TEMPLATE: &[TemplateRow] = &[
    ("exercise", "Übung", "Exercise", "training", "training", true, None, 10),
    ("lesson", "Unterricht", "Lesson", "training", "training", true, None, 20),
    ("stress-exercise", "Atemschutz-Belastungsübung (Übungsstrecke)", "BA stress exercise (training track)", "training", "training", true, Some("stress-exercise"), 30),
    ("ba-briefing", "Atemschutz-Unterweisung", "BA briefing", "training", "training", true, Some("briefing"), 40),
    ("ba-exercise", "Atemschutz-Einsatzübung", "BA exercise", "training", "training", true, Some("exercise-under-ba"), 50),
    ("chemical-suit", "CSA-Übung", "Chemical suit exercise", "training", "training", true, Some("chemical-suit-exercise"), 60),
    ("machinist", "Maschinistenfortbildung", "Pump operator training", "training", "training", true, None, 70),
    ("maintenance", "Arbeitsdienst / Gerätepflege", "Maintenance", "training", "training", true, None, 80),
    ("fire-watch", "Brandsicherheitswache", "Fire watch", SPECIAL.0, "fire-watch", SPECIAL.2, None, 90),
    ("equipment-support", "Unterstützung Gerätewart", "Supporting the equipment officer", SPECIAL.0, SPECIAL.1, SPECIAL.2, None, 92),
    ("fire-safety-education", "Brandschutzerziehung", "Fire safety education", SPECIAL.0, SPECIAL.1, SPECIAL.2, None, 94),
    ("meeting", "Sitzung / Ausschuss", "Meeting / committee", "other", "none", false, None, 100),
    ("staff-meeting", "Dienstbesprechung", "Staff meeting", "other", "none", false, None, 105),
    ("youth", "Jugendfeuerwehrdienst", "Youth fire brigade session", "training", "none", true, None, 110),
];

async fn apply_template(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> Reply {
    let user = authorize(&auth, &jar, &headers, SETTINGS).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let existing: HashSet<String> = sqlx::query_scalar("select key from training.session_type")
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
    let mut added = 0;
    for (key, de, en, category, compensation, counts, record, sort_order) in SESSION_TYPE_TEMPLATE {
        if existing.contains(*key) {
            continue;
        }
        let fields = TypeFields {
            key: (*key).to_string(),
            name: json!({ "de": de, "en": en }),
            category: (*category).to_string(),
            counts_for_participation: *counts,
            compensation: (*compensation).to_string(),
            record: record.map(str::to_string),
            active: true,
            sort_order: *sort_order,
        };
        insert_type(&mut tx, &actor, &fields).await?;
        added += 1;
    }
    tx.commit().await?;
    reply(StatusCode::CREATED, json!({ "added": added }))
}

// ----- sessions: input -----

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionBody {
    version: Option<i32>,
    #[serde(rename = "type")]
    kind: String,
    title: String,
    starts_at: String,
    ends_at: String,
    station_id: Option<String>,
    department_ids: Vec<String>,
    responsible_person_id: Option<String>,
    #[serde(default)]
    instructor_ids: Vec<String>,
    #[serde(default)]
    topic: String,
    #[serde(default)]
    goals: String,
    #[serde(default)]
    procedure: String,
    #[serde(default)]
    material: String,
}

/// `SessionInput` after parsing.
#[derive(Clone)]
struct SessionFields {
    kind: String,
    title: String,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    station_id: Option<String>,
    department_ids: Vec<String>,
    responsible_person_id: Option<String>,
    instructor_ids: Vec<String>,
    topic: String,
    goals: String,
    procedure: String,
    material: String,
}

fn session_fields_of(body: SessionBody) -> ApiResult<(SessionFields, Option<i32>)> {
    if body.kind.is_empty() {
        return Err(min_len("type", "string"));
    }
    let title = body.title.trim().to_string();
    if title.is_empty() {
        return Err(min_len("title", "string"));
    }
    let starts_at = parse_instant("startsAt", &body.starts_at)?;
    let ends_at = parse_instant("endsAt", &body.ends_at)?;
    if let Some(station) = &body.station_id {
        check_uuid("stationId", station)?;
    }
    if body.department_ids.is_empty() {
        return Err(min_len("departmentIds", "array"));
    }
    for (i, id) in body.department_ids.iter().enumerate() {
        check_uuid(&format!("departmentIds.{i}"), id)?;
    }
    if let Some(person) = &body.responsible_person_id {
        check_uuid("responsiblePersonId", person)?;
    }
    for (i, id) in body.instructor_ids.iter().enumerate() {
        check_uuid(&format!("instructorIds.{i}"), id)?;
    }
    if ends_at <= starts_at {
        return Err(invalid("endsAt", "End before start"));
    }
    Ok((
        SessionFields {
            kind: body.kind,
            title,
            starts_at,
            ends_at,
            station_id: body.station_id,
            department_ids: body.department_ids,
            responsible_person_id: body.responsible_person_id,
            instructor_ids: body.instructor_ids,
            topic: body.topic,
            goals: body.goals,
            procedure: body.procedure,
            material: body.material,
        },
        body.version,
    ))
}

// ----- sessions: storage -----

struct SessionRow {
    id: Uuid,
    kind: String,
    title: String,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    station_id: Option<String>,
    department_ids: Vec<String>,
    responsible_person_id: Option<String>,
    instructor_ids: Vec<String>,
    topic: String,
    goals: String,
    procedure: String,
    material: String,
    status: String,
    closed_at: Option<DateTime<Utc>>,
    closed_by: Option<String>,
    version: i32,
}

const SESSION_COLS: &str = "id, type, title, starts_at, ends_at, station_id, department_ids, responsible_person_id, \
    instructor_ids, topic, goals, procedure, material, status, closed_at, closed_by, version";

fn session_row(r: &PgRow) -> SessionRow {
    SessionRow {
        id: r.get("id"),
        kind: r.get("type"),
        title: r.get("title"),
        starts_at: r.get("starts_at"),
        ends_at: r.get("ends_at"),
        station_id: r.get("station_id"),
        department_ids: r.get("department_ids"),
        responsible_person_id: r.get("responsible_person_id"),
        instructor_ids: r.get("instructor_ids"),
        topic: r.get("topic"),
        goals: r.get("goals"),
        procedure: r.get("procedure"),
        material: r.get("material"),
        status: r.get("status"),
        closed_at: r.get("closed_at"),
        closed_by: r.get("closed_by"),
        version: r.get("version"),
    }
}

/// Nest `SessionsService.load`: the session, or `404` when it does not exist or the user may not read any of its
/// departments. `lock` takes the row lock for the rest of the transaction.
async fn load_session(conn: &mut PgConnection, user: &AuthedUser, id: &str, lock: bool) -> ApiResult<SessionRow> {
    let id = parse_id(id)?;
    let sql = format!(
        "select {SESSION_COLS} from training.session where id = $1{}",
        if lock { " for update" } else { "" }
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id).fetch_optional(conn).await?;
    let Some(row) = row else { return Err(ForgaError::not_found()) };
    let session = session_row(&row);
    if !can_any(user, READ, &session.department_ids) {
        return Err(ForgaError::not_found());
    }
    Ok(session)
}

async fn reload_session(conn: &mut PgConnection, id: Uuid) -> ApiResult<SessionRow> {
    let sql = format!("select {SESSION_COLS} from training.session where id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id).fetch_one(conn).await?;
    Ok(session_row(&row))
}

struct AttendanceRow {
    id: Uuid,
    person_id: String,
    status: String,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    role: Option<String>,
    breathing_apparatus: bool,
    kilojoules: Option<i32>,
    passed: Option<bool>,
    injured: bool,
    checked_in_at: Option<DateTime<Utc>>,
    checked_in_via: Option<String>,
    confirmed: bool,
    excuse_reason: Option<String>,
    note: String,
}

async fn load_attendance(conn: &mut PgConnection, session_id: Uuid) -> ApiResult<Vec<AttendanceRow>> {
    let rows = sqlx::query(
        r#"select id, person_id, status, "from", "to", role, breathing_apparatus, kilojoules, passed, injured,
                  checked_in_at, checked_in_via, confirmed, excuse_reason, note
           from training.attendance where session_id = $1 order by id"#,
    )
    .bind(session_id)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .iter()
        .map(|r| AttendanceRow {
            id: r.get("id"),
            person_id: r.get("person_id"),
            status: r.get("status"),
            from: r.get("from"),
            to: r.get("to"),
            role: r.get("role"),
            breathing_apparatus: r.get("breathing_apparatus"),
            kilojoules: r.get("kilojoules"),
            passed: r.get("passed"),
            injured: r.get("injured"),
            checked_in_at: r.get("checked_in_at"),
            checked_in_via: r.get("checked_in_via"),
            confirmed: r.get("confirmed"),
            excuse_reason: r.get("excuse_reason"),
            note: r.get("note"),
        })
        .collect())
}

/// Other sessions of the same departments at the same time.
async fn overlaps(conn: &mut PgConnection, session: &SessionRow) -> ApiResult<Vec<Value>> {
    let rows = sqlx::query(
        r#"select id, title, starts_at from training.session
           where id <> $1 and starts_at < $3 and ends_at > $2 and department_ids && $4
           order by starts_at asc"#,
    )
    .bind(session.id)
    .bind(session.starts_at)
    .bind(session.ends_at)
    .bind(&session.department_ids)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "title": r.get::<String, _>("title"),
                "startsAt": iso(r.get("starts_at")),
            })
        })
        .collect())
}

/// Nest `toDtoFor`: the text of an excuse only for those who record the attendance in one of the departments.
async fn session_dto(conn: &mut PgConnection, user: &AuthedUser, session: &SessionRow, with_overlaps: bool) -> ApiResult<Value> {
    let attendance = load_attendance(&mut *conn, session.id).await?;
    let see_notes = can_any(user, ATTENDANCE, &session.department_ids);
    let overlaps = if with_overlaps { overlaps(&mut *conn, session).await? } else { vec![] };
    let attendance: Vec<Value> = attendance
        .iter()
        .map(|a| {
            json!({
                "personId": a.person_id,
                "status": a.status,
                "from": iso_opt(a.from),
                "to": iso_opt(a.to),
                "role": a.role,
                "breathingApparatus": a.breathing_apparatus,
                "kilojoules": a.kilojoules,
                "passed": a.passed,
                "injured": a.injured,
                "checkedInAt": iso_opt(a.checked_in_at),
                "checkedInVia": a.checked_in_via,
                "confirmed": a.confirmed,
                "excuseReason": a.excuse_reason,
                "note": if see_notes { a.note.as_str() } else { "" },
            })
        })
        .collect();
    Ok(json!({
        "id": session.id.to_string(),
        "type": session.kind,
        "title": session.title,
        "startsAt": iso(session.starts_at),
        "endsAt": iso(session.ends_at),
        "stationId": session.station_id,
        "departmentIds": session.department_ids,
        "responsiblePersonId": session.responsible_person_id,
        "instructorIds": session.instructor_ids,
        "topic": session.topic,
        "goals": session.goals,
        "procedure": session.procedure,
        "material": session.material,
        "status": session.status,
        "closedAt": iso_opt(session.closed_at),
        "closedBy": session.closed_by,
        "attendance": attendance,
        "overlaps": overlaps,
        "version": session.version,
    }))
}

// ----- sessions: history -----

/// History fields of a session. Arrays are shown as Postgres literals (`{a,b}`) like MikroORM's change sets do; the
/// secret of the QR check-in never appears.
async fn session_history_fields(conn: &mut PgConnection, id: Uuid) -> ApiResult<history::Fields> {
    let mut fields = history::load_fields(conn, SESSION, id, &[], &["checkInSecret"])
        .await?
        .unwrap_or_default();
    for key in ["departmentIds", "instructorIds"] {
        let list = match fields.get(key) {
            Some(Value::String(text)) => serde_json::from_str::<Vec<String>>(text).ok(),
            _ => None,
        };
        if let Some(list) = list {
            fields.insert(key.to_string(), json!(format!("{{{}}}", list.join(","))));
        }
    }
    Ok(fields)
}

async fn record_session_created(conn: &mut PgConnection, actor: &HistoryActor, id: Uuid) -> ApiResult<()> {
    let mut fields = session_history_fields(conn, id).await?;
    // Nest never sets these on creation (`undefined`).
    fields.remove("closedAt");
    fields.remove("closedBy");
    history::record_history(
        conn,
        actor,
        HistoryEntry {
            entity: SESSION,
            entity_id: id.to_string(),
            parent: None,
            action: history::CREATED,
            changes: history::created_changes(&fields),
        },
    )
    .await
}

/// Writes the `updated` entry and bumps the version when a historized field changed.
async fn record_session_updated(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    id: Uuid,
    before: &history::Fields,
) -> ApiResult<bool> {
    let after = session_history_fields(conn, id).await?;
    let Some(changes) = history::updated_changes(before, &after) else {
        return Ok(false);
    };
    history::record_history(
        &mut *conn,
        actor,
        HistoryEntry {
            entity: SESSION,
            entity_id: id.to_string(),
            parent: None,
            action: history::UPDATED,
            changes,
        },
    )
    .await?;
    history::bump_version(conn, SESSION, id).await?;
    Ok(true)
}

async fn insert_session(conn: &mut PgConnection, actor: &HistoryActor, f: &SessionFields) -> ApiResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into training.session
           (id, type, title, starts_at, ends_at, station_id, department_ids, responsible_person_id,
            instructor_ids, topic, goals, procedure, material)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)"#,
    )
    .bind(id)
    .bind(&f.kind)
    .bind(&f.title)
    .bind(f.starts_at)
    .bind(f.ends_at)
    .bind(&f.station_id)
    .bind(&f.department_ids)
    .bind(&f.responsible_person_id)
    .bind(&f.instructor_ids)
    .bind(&f.topic)
    .bind(&f.goals)
    .bind(&f.procedure)
    .bind(&f.material)
    .execute(&mut *conn)
    .await?;
    record_session_created(conn, actor, id).await?;
    Ok(id)
}

fn attendance_parent(session_id: Uuid) -> Option<HistoryParent> {
    Some(HistoryParent::new(SESSION, session_id))
}

const ATTENDANCE_RENAMES: &[(&str, &str)] = &[("sessionId", "session")];

// ----- sessions: checks -----

/// Nest `assertPlan`: planning in every one of the departments.
fn assert_plan(user: &AuthedUser, department_ids: &[String]) -> ApiResult<()> {
    if department_ids.iter().all(|d| can_in(user, PLAN, d)) {
        Ok(())
    } else {
        Err(forbidden(PLAN))
    }
}

async fn require_type(conn: &mut PgConnection, key: &str) -> ApiResult<()> {
    let known: bool = sqlx::query_scalar("select exists(select 1 from training.session_type where key = $1)")
        .bind(key)
        .fetch_one(conn)
        .await?;
    if known {
        Ok(())
    } else {
        Err(bad("training.unknownType", json!({ "key": key })))
    }
}

struct SessionTypeInfo {
    category: String,
    compensation: String,
    record: Option<String>,
}

/// Nest `requireType`: the type must exist; returns the fields used when publishing a closed session.
async fn load_type(conn: &mut PgConnection, key: &str) -> ApiResult<SessionTypeInfo> {
    let row = sqlx::query("select category, compensation, record from training.session_type where key = $1")
        .bind(key)
        .fetch_optional(conn)
        .await?;
    let Some(row) = row else {
        return Err(bad("training.unknownType", json!({ "key": key })));
    };
    Ok(SessionTypeInfo {
        category: row.get("category"),
        compensation: row.get("compensation"),
        record: row.get("record"),
    })
}

/// Nest `Audit.log`: written right away, outside the transaction of the change.
async fn audit(auth: &AuthState, user: &AuthedUser, action: &str, details: Value) -> ApiResult<()> {
    auth.audit(action, details, Some(user.id), user.impersonator.as_ref().map(|i| i.id))
        .await
}

/// Nest `publishClosed` payload from the session and its present attendance.
fn session_closed_payload(session: &SessionRow, type_info: &SessionTypeInfo, attendance: &[AttendanceRow]) -> Value {
    let present: Vec<ClosedAttendance<'_>> = attendance
        .iter()
        .filter(|a| a.status == "present")
        .map(|a| ClosedAttendance {
            person_id: &a.person_id,
            from: a.from.unwrap_or(session.starts_at),
            to: a.to.unwrap_or(session.ends_at),
            breathing_apparatus: a.breathing_apparatus,
            injured: a.injured,
            kilojoules: a.kilojoules,
            passed: a.passed,
        })
        .collect();
    events::closed_payload(
        session.id,
        &session.kind,
        &session.title,
        session.starts_at,
        session.ends_at,
        &session.department_ids,
        &type_info.category,
        &type_info.compensation,
        type_info.record.as_deref(),
        &present,
    )
}

/// Minutes before the start from which the QR check-in and the attendance work (setting `training.general`).
async fn check_in_window_start(conn: &mut PgConnection, session: &SessionRow) -> ApiResult<DateTime<Utc>> {
    let value: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'training.general'")
        .fetch_optional(conn)
        .await?;
    let minutes = value
        .as_ref()
        .and_then(|v| v.get("checkInBeforeMinutes"))
        .and_then(Value::as_i64)
        .unwrap_or(30);
    Ok(session.starts_at - Duration::minutes(minutes))
}

// ----- sessions: create / read / update / delete -----

async fn create_session(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, PLAN).await?;
    let (fields, _) = session_fields_of(parse_body(body)?)?;
    assert_plan(&user, &fields.department_ids)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    require_type(&mut tx, &fields.kind).await?;
    let id = insert_session(&mut tx, &actor, &fields).await?;
    let row = reload_session(&mut tx, id).await?;
    let dto = session_dto(&mut tx, &user, &row, true).await?;
    tx.commit().await?;
    reply(StatusCode::CREATED, dto)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeriesBody {
    session: SessionBody,
    interval_weeks: i64,
    until: String,
}

/// Creates the session and copies of it every `intervalWeeks` weeks until the given date (at most 60).
async fn create_series(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, PLAN).await?;
    let body: SeriesBody = parse_body(body)?;
    let (fields, _) = session_fields_of(body.session)?;
    if !(1..=8).contains(&body.interval_weeks) {
        return Err(invalid("intervalWeeks", "Expected a whole number between 1 and 8"));
    }
    let until = parse_day("until", &body.until)?;
    assert_plan(&user, &fields.department_ids)?;
    let last = day_after(until) - Duration::milliseconds(1);
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    require_type(&mut tx, &fields.kind).await?;
    let mut created = Vec::new();
    for i in 0..60 {
        let shift = i * body.interval_weeks * 7;
        let starts_at = add_berlin_days(fields.starts_at, shift);
        if starts_at > last {
            break;
        }
        let ends_at = add_berlin_days(fields.ends_at, shift);
        let copy = SessionFields {
            starts_at,
            ends_at,
            ..fields.clone()
        };
        created.push(insert_session(&mut tx, &actor, &copy).await?);
    }
    let mut out = Vec::with_capacity(created.len());
    for id in created {
        let row = reload_session(&mut tx, id).await?;
        out.push(session_dto(&mut tx, &user, &row, false).await?);
    }
    tx.commit().await?;
    reply(StatusCode::CREATED, json!(out))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CopyBody {
    from: String,
    to: String,
    weeks: i64,
    department_id: Option<String>,
}

/// Identifies a copy: same type, title, start and departments.
fn copy_key(kind: &str, title: &str, starts_at: DateTime<Utc>, department_ids: &[String]) -> String {
    let mut ids = department_ids.to_vec();
    ids.sort();
    format!("{kind}|{title}|{}|{}", starts_at.timestamp_millis(), ids.join(","))
}

/// Copies the sessions of the period the user may plan in all their departments; existing copies are skipped.
async fn copy_sessions(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, PLAN).await?;
    let body: CopyBody = parse_body(body)?;
    let from = parse_day("from", &body.from)?;
    let to = parse_day("to", &body.to)?;
    if !(1..=104).contains(&body.weeks) {
        return Err(invalid("weeks", "Expected a whole number between 1 and 104"));
    }
    if let Some(department) = &body.department_id {
        check_uuid("departmentId", department)?;
    }
    if body.to < body.from {
        return Err(invalid("to", "End before start"));
    }
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let sql = format!(
        "select {SESSION_COLS} from training.session
         where starts_at >= $1 and starts_at < $2 and ($3::text is null or department_ids && array[$3]::text[])
         order by starts_at asc"
    );
    let sources: Vec<SessionRow> = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(day_start(from))
        .bind(day_after(to))
        .bind(&body.department_id)
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(session_row)
        .filter(|s| s.department_ids.iter().all(|d| can_in(&user, PLAN, d)))
        .collect();
    let shift = body.weeks * 7;
    let shifted: Vec<(SessionRow, DateTime<Utc>, DateTime<Utc>)> = sources
        .into_iter()
        .map(|s| {
            let starts_at = add_berlin_days(s.starts_at, shift);
            let ends_at = add_berlin_days(s.ends_at, shift);
            (s, starts_at, ends_at)
        })
        .collect();
    let mut known: HashSet<String> = HashSet::new();
    if !shifted.is_empty() {
        let starts: Vec<DateTime<Utc>> = shifted.iter().map(|(_, s, _)| *s).collect();
        let sql = format!("select {SESSION_COLS} from training.session where starts_at = any($1)");
        for r in sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(&starts).fetch_all(&mut *tx).await? {
            let s = session_row(&r);
            known.insert(copy_key(&s.kind, &s.title, s.starts_at, &s.department_ids));
        }
    }
    let mut created = 0;
    for (source, starts_at, ends_at) in &shifted {
        let key = copy_key(&source.kind, &source.title, *starts_at, &source.department_ids);
        if !known.insert(key) {
            continue;
        }
        let fields = SessionFields {
            kind: source.kind.clone(),
            title: source.title.clone(),
            starts_at: *starts_at,
            ends_at: *ends_at,
            station_id: source.station_id.clone(),
            department_ids: source.department_ids.clone(),
            responsible_person_id: source.responsible_person_id.clone(),
            instructor_ids: source.instructor_ids.clone(),
            topic: source.topic.clone(),
            goals: source.goals.clone(),
            procedure: source.procedure.clone(),
            material: source.material.clone(),
        };
        insert_session(&mut tx, &actor, &fields).await?;
        created += 1;
    }
    tx.commit().await?;
    reply(
        StatusCode::OK,
        json!({ "created": created, "skipped": shifted.len() - created }),
    )
}

async fn session_detail(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let user = session_only(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let row = load_session(&mut conn, &user, &id, false).await?;
    let dto = session_dto(&mut conn, &user, &row, true).await?;
    reply(StatusCode::OK, dto)
}

async fn update_session(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, PLAN).await?;
    let (fields, version) = session_fields_of(parse_body(body)?)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let session = load_session(&mut tx, &user, &id, true).await?;
    assert_version(session.version, version)?;
    let mut departments = session.department_ids.clone();
    for d in &fields.department_ids {
        if !departments.contains(d) {
            departments.push(d.clone());
        }
    }
    assert_plan(&user, &departments)?;
    if session.status == "closed" {
        return Err(conflict("training.closed", json!({})));
    }
    require_type(&mut tx, &fields.kind).await?;
    let before = session_history_fields(&mut tx, session.id).await?;
    sqlx::query(
        r#"update training.session set type = $2, title = $3, starts_at = $4, ends_at = $5, station_id = $6,
               department_ids = $7, responsible_person_id = $8, instructor_ids = $9, topic = $10, goals = $11,
               procedure = $12, material = $13
           where id = $1"#,
    )
    .bind(session.id)
    .bind(&fields.kind)
    .bind(&fields.title)
    .bind(fields.starts_at)
    .bind(fields.ends_at)
    .bind(&fields.station_id)
    .bind(&fields.department_ids)
    .bind(&fields.responsible_person_id)
    .bind(&fields.instructor_ids)
    .bind(&fields.topic)
    .bind(&fields.goals)
    .bind(&fields.procedure)
    .bind(&fields.material)
    .execute(&mut *tx)
    .await?;
    record_session_updated(&mut tx, &actor, session.id, &before).await?;
    let row = reload_session(&mut tx, session.id).await?;
    let dto = session_dto(&mut tx, &user, &row, true).await?;
    tx.commit().await?;
    reply(StatusCode::OK, dto)
}

async fn remove_session(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = authorize(&auth, &jar, &headers, PLAN).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let session = load_session(&mut tx, &user, &id, true).await?;
    assert_plan(&user, &session.department_ids)?;
    if session.status == "closed" {
        return Err(conflict("training.closed", json!({})));
    }
    // The attendance rows go with the session (orphan removal in Nest); each is a deleted record in the history.
    for row in load_attendance(&mut tx, session.id).await? {
        history::record_deleted(&mut tx, &actor, ATTENDANCE_ENTITY, row.id, attendance_parent(session.id)).await?;
    }
    history::record_deleted(&mut tx, &actor, SESSION, session.id, None).await?;
    sqlx::query("delete from training.session where id = $1")
        .bind(session.id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("delete from core.attachment where owner_type = 'training.session' and owner_id = $1")
        .bind(session.id.to_string())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ----- attendance -----

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttendanceBody {
    person_id: String,
    status: String,
    from: Option<String>,
    to: Option<String>,
    role: Option<String>,
    #[serde(default)]
    breathing_apparatus: bool,
    kilojoules: Option<i64>,
    passed: Option<bool>,
    #[serde(default)]
    injured: bool,
    checked_in_at: Option<String>,
}

/// `AttendanceInput` after parsing.
struct AttendanceInput {
    person_id: String,
    status: String,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    role: Option<String>,
    breathing_apparatus: bool,
    kilojoules: Option<i32>,
    passed: Option<bool>,
    injured: bool,
    checked_in_at: Option<DateTime<Utc>>,
}

fn parse_attendance(body: Value) -> ApiResult<Vec<AttendanceInput>> {
    let items: Vec<AttendanceBody> = parse_body(body)?;
    items
        .into_iter()
        .enumerate()
        .map(|(i, a)| {
            let at = |field: &str| format!("{i}.{field}");
            check_uuid(&at("personId"), &a.person_id)?;
            let status = one_of(&at("status"), a.status, &["present", "excused", "absent"])?;
            let instant = |field: &str, value: Option<String>| value.map(|v| parse_instant(&at(field), &v)).transpose();
            let kilojoules = match a.kilojoules {
                None => None,
                Some(k) if (0..=i64::from(i32::MAX)).contains(&k) => Some(k as i32),
                Some(_) => return Err(invalid(&at("kilojoules"), "Too small: expected number to be >=0")),
            };
            Ok(AttendanceInput {
                person_id: a.person_id,
                status,
                from: instant("from", a.from)?,
                to: instant("to", a.to)?,
                role: a.role,
                breathing_apparatus: a.breathing_apparatus,
                kilojoules,
                passed: a.passed,
                injured: a.injured,
                checked_in_at: instant("checkedInAt", a.checked_in_at)?,
            })
        })
        .collect()
}

/// Own times of a person present: end after start, inside the session give or take the tolerance.
fn assert_times(session: &SessionRow, a: &AttendanceInput) -> ApiResult<()> {
    let from = a.from.unwrap_or(session.starts_at);
    let to = a.to.unwrap_or(session.ends_at);
    if to <= from {
        return Err(bad("training.attendanceEndBeforeStart", json!({ "personId": a.person_id })));
    }
    let tolerance = Duration::minutes(ATTENDANCE_TOLERANCE_MINUTES);
    if from < session.starts_at - tolerance || to > session.ends_at + tolerance {
        return Err(bad("training.attendanceOutsideSession", json!({ "personId": a.person_id })));
    }
    Ok(())
}

/// An unconfirmed QR check-in the client did not know yet (or no longer lists): it is kept.
fn unseen(row: Option<&AttendanceRow>, input: Option<&AttendanceInput>) -> bool {
    let Some(row) = row else { return false };
    let Some(checked_in_at) = row.checked_in_at else { return false };
    if row.confirmed {
        return false;
    }
    match input.and_then(|a| a.checked_in_at) {
        None => true,
        Some(known) => known.timestamp_millis() != checked_in_at.timestamp_millis(),
    }
}

/// A session with a person present counts as held, otherwise it is planned.
async fn sync_status(conn: &mut PgConnection, actor: &HistoryActor, session_id: Uuid, before: &history::Fields) -> ApiResult<()> {
    let any_present: bool = sqlx::query_scalar(
        "select exists(select 1 from training.attendance where session_id = $1 and status = 'present')",
    )
    .bind(session_id)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query("update training.session set status = $2 where id = $1")
        .bind(session_id)
        .bind(if any_present { "held" } else { "planned" })
        .execute(&mut *conn)
        .await?;
    record_session_updated(conn, actor, session_id, before).await?;
    Ok(())
}

/// Replaces the attendance list (Nest `setAttendance`).
async fn set_attendance(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, ATTENDANCE).await?;
    let input = parse_attendance(body)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let session = load_session(&mut tx, &user, &id, true).await?;
    if !can_any(&user, ATTENDANCE, &session.department_ids) {
        return Err(forbidden(ATTENDANCE));
    }
    if session.status == "closed" {
        return Err(conflict("training.closed", json!({})));
    }
    let ids: Vec<&str> = input.iter().map(|a| a.person_id.as_str()).collect();
    if ids.iter().collect::<HashSet<_>>().len() != ids.len() {
        return Err(bad("training.personTwice", json!({})));
    }
    let rows = load_attendance(&mut tx, session.id).await?;
    let listed: HashSet<&str> = rows.iter().map(|r| r.person_id.as_str()).collect();
    let added: Vec<&str> = ids.iter().copied().filter(|p| !listed.contains(p)).collect();
    if !added.is_empty() {
        // Persons whose processing is restricted (Art. 18) cannot be added while privacy is active.
        let not_restricted =
            forga_core::privacy::not_restricted_sql(&auth.db.pool, "p.id::text").await;
        let known_sql = format!(
            r#"select p.id::text from masterdata.person p
               where p.id::text = any($1)
                 {not_restricted}"#
        );
        let known: HashSet<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(known_sql.as_str()))
            .bind(added.iter().map(|p| p.to_lowercase()).collect::<Vec<_>>())
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
        if let Some(unknown) = added.iter().find(|p| !known.contains(&p.to_lowercase())) {
            return Err(bad("training.unknownPerson", json!({ "personId": unknown })));
        }
    }
    if input.iter().any(|a| a.status != "excused") && Utc::now() < check_in_window_start(&mut tx, &session).await? {
        return Err(bad("training.notStarted", json!({})));
    }
    for a in input.iter().filter(|a| a.status == "present") {
        assert_times(&session, a)?;
    }
    let session_before = session_history_fields(&mut tx, session.id).await?;
    let existing: HashMap<&str, &AttendanceRow> = rows.iter().map(|r| (r.person_id.as_str(), r)).collect();
    let list: Vec<&AttendanceInput> = input
        .iter()
        .filter(|a| !unseen(existing.get(a.person_id.as_str()).copied(), Some(a)))
        .collect();

    // Rows no longer listed go (history: deleted); rows in the list are updated in place or added.
    for row in &rows {
        if !ids.contains(&row.person_id.as_str()) && !unseen(Some(row), None) {
            history::record_deleted(&mut tx, &actor, ATTENDANCE_ENTITY, row.id, attendance_parent(session.id)).await?;
            sqlx::query("delete from training.attendance where id = $1")
                .bind(row.id)
                .execute(&mut *tx)
                .await?;
        }
    }
    for a in list {
        match existing.get(a.person_id.as_str()) {
            Some(row) => {
                let before = history::load_fields(&mut tx, ATTENDANCE_ENTITY, row.id, ATTENDANCE_RENAMES, &[])
                    .await?
                    .unwrap_or_default();
                // Saving the list confirms QR check-ins.
                sqlx::query(
                    r#"update training.attendance set status = $2, "from" = $3, "to" = $4, role = $5,
                           breathing_apparatus = $6, kilojoules = $7, passed = $8, injured = $9, confirmed = true
                       where id = $1"#,
                )
                .bind(row.id)
                .bind(&a.status)
                .bind(a.from)
                .bind(a.to)
                .bind(&a.role)
                .bind(a.breathing_apparatus)
                .bind(a.kilojoules)
                .bind(a.passed)
                .bind(a.injured)
                .execute(&mut *tx)
                .await?;
                history::record_updated(
                    &mut tx,
                    &actor,
                    ATTENDANCE_ENTITY,
                    row.id,
                    attendance_parent(session.id),
                    &before,
                    ATTENDANCE_RENAMES,
                )
                .await?;
            }
            None => {
                let row_id = Uuid::now_v7();
                sqlx::query(
                    r#"insert into training.attendance
                       (id, session_id, person_id, status, "from", "to", role, breathing_apparatus, kilojoules,
                        passed, injured, checked_in_at, confirmed)
                       values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, null, true)"#,
                )
                .bind(row_id)
                .bind(session.id)
                .bind(&a.person_id)
                .bind(&a.status)
                .bind(a.from)
                .bind(a.to)
                .bind(&a.role)
                .bind(a.breathing_apparatus)
                .bind(a.kilojoules)
                .bind(a.passed)
                .bind(a.injured)
                .execute(&mut *tx)
                .await?;
                // `checkedInVia` and `excuseReason` are never set by Nest here (`undefined`).
                history::record_created_skipping(
                    &mut tx,
                    &actor,
                    ATTENDANCE_ENTITY,
                    row_id,
                    attendance_parent(session.id),
                    ATTENDANCE_RENAMES,
                    &["checkedInVia", "excuseReason"],
                )
                .await?;
            }
        }
    }
    sync_status(&mut tx, &actor, session.id, &session_before).await?;
    let row = reload_session(&mut tx, session.id).await?;
    let dto = session_dto(&mut tx, &user, &row, true).await?;
    tx.commit().await?;
    reply(StatusCode::OK, dto)
}

/// Closing creates the records and compensation / equipment entries in other modules (event `training.session.closed`).
async fn close_session(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, CLOSE).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let session = load_session(&mut tx, &user, &id, true).await?;
    if !can_any(&user, CLOSE, &session.department_ids) {
        return Err(forbidden(CLOSE));
    }
    if session.status != "held" {
        return Err(conflict("training.notHeld", json!({ "status": session.status })));
    }
    if Utc::now() < session.starts_at {
        return Err(conflict("training.notStarted", json!({})));
    }
    let attendance = load_attendance(&mut tx, session.id).await?;
    let unconfirmed = attendance.iter().filter(|a| !a.confirmed).count();
    if unconfirmed > 0 {
        return Err(conflict("training.unconfirmedCheckIns", json!({ "count": unconfirmed })));
    }
    let type_info = load_type(&mut tx, &session.kind).await?;
    let before = session_history_fields(&mut tx, session.id).await?;
    let closed_at = Utc::now();
    sqlx::query("update training.session set status = 'closed', closed_at = $2, closed_by = $3 where id = $1")
        .bind(session.id)
        .bind(closed_at)
        .bind(&user.display_name)
        .execute(&mut *tx)
        .await?;
    record_session_updated(&mut tx, &actor, session.id, &before).await?;
    let row = reload_session(&mut tx, session.id).await?;
    let dto = session_dto(&mut tx, &user, &row, true).await?;
    let payload = session_closed_payload(&row, &type_info, &attendance);
    tx.commit().await?;
    audit(
        &auth,
        &user,
        "training.session-closed",
        json!({
            "sessionId": row.id.to_string(),
            "title": row.title,
            "startsAt": iso(row.starts_at),
            "present": attendance.iter().filter(|a| a.status == "present").count(),
        }),
    )
    .await?;
    events::publish_closed(&auth, payload).await;
    reply(StatusCode::OK, dto)
}

/// Reopens a closed session; receivers withdraw derived data until it is closed again.
async fn reopen_session(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, CLOSE).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let session = load_session(&mut tx, &user, &id, true).await?;
    if !can_any(&user, CLOSE, &session.department_ids) {
        return Err(forbidden(CLOSE));
    }
    if session.status != "closed" {
        return Err(conflict("training.notClosed", json!({})));
    }
    let before = session_history_fields(&mut tx, session.id).await?;
    sqlx::query("update training.session set status = 'held', closed_at = null, closed_by = null where id = $1")
        .bind(session.id)
        .execute(&mut *tx)
        .await?;
    record_session_updated(&mut tx, &actor, session.id, &before).await?;
    let row = reload_session(&mut tx, session.id).await?;
    let dto = session_dto(&mut tx, &user, &row, true).await?;
    tx.commit().await?;
    audit(
        &auth,
        &user,
        "training.session-reopened",
        json!({
            "sessionId": row.id.to_string(),
            "title": row.title,
            "startsAt": iso(row.starts_at),
        }),
    )
    .await?;
    events::publish_reopened(&auth, row.id).await;
    reply(StatusCode::OK, dto)
}

/// Publishes the closing of all closed sessions of a period again (for modules installed later).
async fn republish(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, CLOSE).await?;
    if !is_brigade(&user, CLOSE) {
        return Err(forbidden(CLOSE));
    }
    #[derive(Deserialize)]
    struct Range {
        from: String,
        to: String,
    }
    let range: Range = parse_body(body)?;
    let from = day_start(parse_day("from", &range.from)?);
    let to = day_after(parse_day("to", &range.to)?);
    let mut conn = auth.db.pool.acquire().await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "select {SESSION_COLS} from training.session where status = 'closed' and starts_at >= $1 and starts_at < $2 order by starts_at asc"
    )))
    .bind(from)
    .bind(to)
    .fetch_all(&mut *conn)
    .await?;
    let mut count = 0usize;
    for row in &rows {
        let session = session_row(row);
        let type_info = load_type(&mut conn, &session.kind).await?;
        let attendance = load_attendance(&mut conn, session.id).await?;
        let payload = session_closed_payload(&session, &type_info, &attendance);
        events::publish_closed(&auth, payload).await;
        count += 1;
    }
    reply(StatusCode::OK, json!({ "sessions": count }))
}

/// Discards an unconfirmed QR check-in: the row goes, or returns to the excuse the person had sent before.
async fn discard_check_in(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, person_id)): Path<(String, String)>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, ATTENDANCE).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let session = load_session(&mut tx, &user, &id, true).await?;
    if !can_any(&user, ATTENDANCE, &session.department_ids) {
        return Err(forbidden(ATTENDANCE));
    }
    if session.status == "closed" {
        return Err(conflict("training.closed", json!({})));
    }
    let rows = load_attendance(&mut tx, session.id).await?;
    let row = rows.iter().find(|a| a.person_id == person_id);
    let row = match row {
        Some(row) if row.checked_in_at.is_some() && !row.confirmed => row,
        _ => return Err(conflict("training.noUnconfirmedCheckIn", json!({}))),
    };
    let session_before = session_history_fields(&mut tx, session.id).await?;
    if row.excuse_reason.is_some() || !row.note.is_empty() {
        let before = history::load_fields(&mut tx, ATTENDANCE_ENTITY, row.id, ATTENDANCE_RENAMES, &[])
            .await?
            .unwrap_or_default();
        sqlx::query(
            "update training.attendance set status = 'excused', checked_in_at = null, checked_in_via = null, \
             confirmed = true where id = $1",
        )
        .bind(row.id)
        .execute(&mut *tx)
        .await?;
        history::record_updated(
            &mut tx,
            &actor,
            ATTENDANCE_ENTITY,
            row.id,
            attendance_parent(session.id),
            &before,
            ATTENDANCE_RENAMES,
        )
        .await?;
    } else {
        history::record_deleted(&mut tx, &actor, ATTENDANCE_ENTITY, row.id, attendance_parent(session.id)).await?;
        sqlx::query("delete from training.attendance where id = $1")
            .bind(row.id)
            .execute(&mut *tx)
            .await?;
    }
    sync_status(&mut tx, &actor, session.id, &session_before).await?;
    let row = reload_session(&mut tx, session.id).await?;
    let dto = session_dto(&mut tx, &user, &row, true).await?;
    tx.commit().await?;
    reply(StatusCode::OK, dto)
}

#[cfg(test)]
mod berlin_time_tests {
    use super::*;

    fn iso(at: DateTime<Utc>) -> String {
        at.to_rfc3339_opts(SecondsFormat::Millis, true)
    }

    fn day(text: &str) -> NaiveDate {
        NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn local_times_are_interpreted_in_europe_berlin_including_summer_time() {
        let local = |text: &str| NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").unwrap();
        assert_eq!(iso(berlin_time(local("2026-10-21T13:05:00"))), "2026-10-21T11:05:00.000Z");
        assert_eq!(iso(berlin_time(local("2026-12-21T13:05:00"))), "2026-12-21T12:05:00.000Z");
    }

    #[test]
    fn days_start_and_end_in_german_time_also_across_daylight_saving_changes() {
        assert_eq!(iso(day_start(day("2026-07-01"))), "2026-06-30T22:00:00.000Z");
        assert_eq!(iso(day_start(day("2026-01-01"))), "2025-12-31T23:00:00.000Z");
        assert_eq!(iso(day_after(day("2026-10-24"))), "2026-10-24T22:00:00.000Z");
        assert_eq!(iso(day_after(day("2026-10-25"))), "2026-10-25T23:00:00.000Z");
    }

    #[test]
    fn a_weekly_session_keeps_its_local_time_across_the_change_to_winter_time() {
        // Friday 23 Oct 2026 19:00 CEST -> Friday 30 Oct 2026 19:00 CET.
        let start = DateTime::parse_from_rfc3339("2026-10-23T17:00:00Z").unwrap().with_timezone(&Utc);
        assert_eq!(iso(add_berlin_days(start, 7)), "2026-10-30T18:00:00.000Z");
    }
}
