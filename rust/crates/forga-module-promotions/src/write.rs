//! Promotions write routes (Nest `PromotionsController` / `PromotionsService`): promotion lists, their entries and
//! decisions, and exclusions.
//!
//! Every change runs in one transaction and writes `core.history` entries for the historized entities
//! (`promotions.promotion_list`, `promotions.exclusion`, and the rank assignment an executed list enters in the person
//! file) with `forga_core::history`. Audit entries (`promotions.list-decided`, `promotions.list-executed`) are written
//! like Nest `Audit.log`, independent of the transaction.

use std::cmp::Ordering;
use std::collections::HashSet;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, Utc};
use forga_core::access::{assert_version, can_in, forbidden, is_brigade};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{missing_field, ApiResult, ForgaError};
use forga_core::events::{self, names, EventContext};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor, HistoryParent};
use forga_core::validate::{invalid, parse_body, parse_uuid, text};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use super::{candidates_inner, rank_order};

const READ: &str = "promotions.read";
const PROPOSE: &str = "promotions.propose";
const DECIDE: &str = "promotions.decide";
const EXCLUDE: &str = "promotions.exclude";

const LIST: &str = "promotions.promotion_list";
const EXCLUSION: &str = "promotions.exclusion";
const RANK_ASSIGNMENT: &str = "masterdata.rank_assignment";
const PERSON: &str = "masterdata.person";

/// Fields Nest never sets when it creates a list (`undefined`): they stay out of the `created` history entry.
const LIST_CREATE_SKIP: &[&str] = &["decidedOn", "decidedBy", "executedAt"];

const LIST_COLS: &str = "id, title, reference_date, effective_date, status, entries, notes, decided_on, decided_by, \
    executed_at, version";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/promotions/lists", post(create_list))
        .route("/api/promotions/lists/{id}", put(update_list).delete(remove_list))
        .route("/api/promotions/lists/{id}/refresh", post(refresh_list))
        .route("/api/promotions/lists/{id}/entries", post(add_manual))
        .route(
            "/api/promotions/lists/{id}/entries/{person_id}",
            put(update_entry).delete(remove_manual),
        )
        .route("/api/promotions/lists/{id}/decide", post(decide))
        .route("/api/promotions/lists/{id}/reopen", post(reopen))
        .route("/api/promotions/lists/{id}/execute", post(execute))
        .route("/api/promotions/exclusions", post(create_exclusion))
        .route(
            "/api/promotions/exclusions/{id}",
            put(update_exclusion).delete(remove_exclusion),
        )
        .with_state(auth)
}

// ----- helpers -----

type Reply = ApiResult<(StatusCode, Json<Value>)>;

fn ok(value: Value) -> Reply {
    Ok((StatusCode::OK, Json(value)))
}

fn created(value: Value) -> Reply {
    Ok((StatusCode::CREATED, Json(value)))
}

fn bad(code: &str) -> ForgaError {
    ForgaError::bad_request(code)
}

fn conflict(code: &str) -> ForgaError {
    ForgaError::conflict(code)
}

fn not_found() -> ForgaError {
    ForgaError::not_found()
}

/// CSRF, session and the permission held anywhere (Nest `@RequirePermissions`).
async fn authorize(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap, permission: &str) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    require_permission(auth, &user, permission).await?;
    Ok(user)
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `z.string().regex(/^\d{4}-\d{2}-\d{2}$/)` of the list contracts (no calendar check).
fn pattern_date(path: &str, value: &str) -> ApiResult<()> {
    let bytes = value.as_bytes();
    let ok = bytes.len() == 10
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| if i == 4 || i == 7 { *b == b'-' } else { b.is_ascii_digit() });
    if ok {
        Ok(())
    } else {
        Err(invalid(path, "Invalid string: must match pattern /^\\d{4}-\\d{2}-\\d{2}$/"))
    }
}

/// `z.iso.date()`: a real calendar day.
fn iso_date(path: &str, value: &str) -> ApiResult<()> {
    forga_core::validate::check_date(path, value)
}

fn required_version(version: Option<i32>) -> ApiResult<i32> {
    version.ok_or_else(|| missing_field("version"))
}

/// Sort key approximating `localeCompare(…, 'de')`: case-insensitive, umlauts with their base letter.
fn collation_key(value: &str) -> String {
    value
        .chars()
        .flat_map(|c| match c {
            'ä' | 'Ä' => vec!['a'],
            'ö' | 'Ö' => vec!['o'],
            'ü' | 'Ü' => vec!['u'],
            'ß' => vec!['s', 's'],
            other => other.to_lowercase().collect(),
        })
        .collect()
}

fn collate(a: &str, b: &str) -> Ordering {
    collation_key(a)
        .cmp(&collation_key(b))
        .then_with(|| b.cmp(a))
}

fn by_name(a: &Value, b: &Value) -> Ordering {
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    collate(&text(a, "lastName"), &text(b, "lastName")).then_with(|| collate(&text(a, "firstName"), &text(b, "firstName")))
}

/// Nest `Audit.log`: writes immediately, independent of the caller's transaction.
async fn audit(pool: &PgPool, user: &AuthedUser, action: &str, details: Value) -> ApiResult<()> {
    sqlx::query(
        r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
           values ($1, now(), $2, $5, $3, $4)"#,
    )
    .bind(Uuid::now_v7())
    .bind(user.id.to_string())
    .bind(action)
    .bind(details)
    .bind(user.impersonator_id())
    .execute(pool)
    .await?;
    Ok(())
}

/// Does the user hold the permission in the department (`null` department: brigade-wide only)?
fn can_dept(user: &AuthedUser, permission: &str, department_id: Option<&str>) -> bool {
    match department_id {
        Some(department) => can_in(user, permission, department),
        None => is_brigade(user, permission),
    }
}

// ----- list rows -----

struct ListRow {
    id: Uuid,
    title: String,
    reference_date: String,
    effective_date: String,
    status: String,
    entries: Vec<Value>,
    notes: String,
    decided_on: Option<String>,
    decided_by: Option<String>,
    executed_at: Option<DateTime<Utc>>,
    version: i32,
}

impl ListRow {
    fn from_row(r: &sqlx::postgres::PgRow) -> ListRow {
        let entries: Value = r.get("entries");
        ListRow {
            id: r.get("id"),
            title: r.get("title"),
            reference_date: r.get("reference_date"),
            effective_date: r.get("effective_date"),
            status: r.get("status"),
            entries: entries.as_array().cloned().unwrap_or_default(),
            notes: r.get("notes"),
            decided_on: r.get("decided_on"),
            decided_by: r.get("decided_by"),
            executed_at: r.get("executed_at"),
            version: r.get("version"),
        }
    }

    /// Nest `toListDto`: `excluded` is empty.
    fn dto(&self) -> Value {
        json!({
            "id": self.id.to_string(),
            "title": self.title,
            "referenceDate": self.reference_date,
            "effectiveDate": self.effective_date,
            "status": self.status,
            "entries": self.entries,
            "excluded": [],
            "decidedOn": self.decided_on,
            "decidedBy": self.decided_by,
            "executedAt": self.executed_at.map(iso),
            "notes": self.notes,
            "version": self.version,
        })
    }
}

/// The list locked for the change; `404` when unknown.
async fn load_list(conn: &mut PgConnection, id: Uuid) -> ApiResult<ListRow> {
    let sql = format!("select {LIST_COLS} from promotions.promotion_list where id = $1 for update");
    let row = sqlx::query(&sql).bind(id).fetch_optional(&mut *conn).await?.ok_or_else(not_found)?;
    Ok(ListRow::from_row(&row))
}

/// A draft list of the expected version (Nest `draft`).
async fn load_draft(conn: &mut PgConnection, id: Uuid, version: i32) -> ApiResult<ListRow> {
    let list = load_list(conn, id).await?;
    assert_version(list.version, Some(version))?;
    if list.status != "draft" {
        return Err(conflict("promotions.notDraft"));
    }
    Ok(list)
}

fn list_id(id: &str) -> ApiResult<Uuid> {
    Uuid::parse_str(id).map_err(|_| not_found())
}

async fn save_entries(conn: &mut PgConnection, id: Uuid, entries: &[Value]) -> ApiResult<()> {
    sqlx::query("update promotions.promotion_list set entries = $2 where id = $1")
        .bind(id)
        .bind(Value::Array(entries.to_vec()))
        .execute(conn)
        .await?;
    Ok(())
}

/// History entry of the change and the new version (MikroORM issues no update for an unchanged entity).
async fn finish_update(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    table: &str,
    id: Uuid,
    before: &history::Fields,
) -> ApiResult<()> {
    if history::record_updated(conn, actor, table, id, None, before, &[]).await? {
        history::bump_version(conn, table, id).await?;
    }
    Ok(())
}

async fn fresh_list(conn: &mut PgConnection, id: Uuid) -> ApiResult<ListRow> {
    let sql = format!("select {LIST_COLS} from promotions.promotion_list where id = $1");
    let row = sqlx::query(&sql).bind(id).fetch_optional(conn).await?.ok_or_else(not_found)?;
    Ok(ListRow::from_row(&row))
}

// ----- persons (masterdata / privacy, read directly) -----

struct Career {
    id: Uuid,
    first_name: String,
    last_name: String,
    primary_department_id: Option<String>,
    /// Latest rank assignment.
    rank: Option<String>,
    rank_since: Option<String>,
}

/// Person snapshot with the facts of a list entry (Nest `careers([id])` + `careerFacts`).
async fn load_career(conn: &mut PgConnection, id: Uuid) -> ApiResult<Option<Career>> {
    let row = sqlx::query(
        r#"select id, first_name, last_name, status, joined_on::text as joined_on from masterdata.person where id = $1"#,
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let today = forga_core::validate::berlin_today();
    let department: Option<String> = sqlx::query_scalar(
        r#"select department_id::text from masterdata.membership
           where person_id = $1 and "from" <= $2::date and ("to" is null or "to" >= $2::date)
           order by "primary" desc, "from" asc limit 1"#,
    )
    .bind(id)
    .bind(&today)
    .fetch_optional(&mut *conn)
    .await?;
    let rank = sqlx::query(
        r#"select rank, since::text as since from masterdata.rank_assignment
           where person_id = $1 order by since desc, id desc limit 1"#,
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let status: String = row.get("status");
    let joined_on: Option<String> = row.get("joined_on");
    let (rank, rank_since) = match rank {
        Some(r) => (Some(r.get::<String, _>("rank")), Some(r.get::<String, _>("since"))),
        None => (
            if status == "probation" { Some("probation".to_string()) } else { None },
            joined_on.clone(),
        ),
    };
    Ok(Some(Career {
        id: row.get("id"),
        first_name: row.get("first_name"),
        last_name: row.get("last_name"),
        primary_department_id: department,
        rank,
        rank_since,
    }))
}

async fn is_restricted(pool: &PgPool, person_id: &str) -> ApiResult<bool> {
    forga_core::privacy::is_restricted(pool, person_id).await
}

/// Nest `persons.restrictedIds()` / `ProcessingRestrictions` for Art. 18 list/candidates reads.
pub(crate) async fn restricted_ids(pool: &PgPool) -> ApiResult<HashSet<String>> {
    forga_core::privacy::restricted_ids(pool, None).await
}

// ----- evaluation -----

/// Entries for the candidates fulfilled or within the preview; excluded persons do not appear (Nest
/// `evaluateEntries`). Decisions and comments of unchanged entries are kept, manual entries stay.
async fn evaluate_entries(auth: &AuthState, reference_date: &str, previous: &[Value]) -> ApiResult<Vec<Value>> {
    let candidates = candidates_inner(auth, reference_date).await?;
    // Persons whose processing is restricted (Art. 18) are not offered.
    let restricted = restricted_ids(&auth.db.pool).await?;
    let str_of = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
    let before = |person_id: &str| previous.iter().find(|e| str_of(e, "personId").as_deref() == Some(person_id));

    let mut evaluated: Vec<Value> = Vec::new();
    for c in &candidates {
        let state = str_of(c, "state").unwrap_or_default();
        let Some(target_rank) = str_of(c, "targetRank") else { continue };
        if state != "fulfilled" && state != "preview" {
            continue;
        }
        let person_id = str_of(c, "personId").unwrap_or_default();
        if restricted.contains(&person_id) {
            continue;
        }
        let old = before(&person_id);
        let kept = old.filter(|o| {
            str_of(o, "targetRank").as_deref() == Some(target_rank.as_str())
                && str_of(o, "state").as_deref() != Some("manual")
        });
        let (decision, comment) = match kept {
            Some(o) => (
                o.get("decision").cloned().unwrap_or_else(|| json!("defer")),
                o.get("comment").cloned().unwrap_or_else(|| json!("")),
            ),
            None => (json!(if state == "fulfilled" { "promote" } else { "defer" }), json!("")),
        };
        evaluated.push(json!({
            "personId": person_id,
            "firstName": c.get("firstName").cloned().unwrap_or(Value::Null),
            "lastName": c.get("lastName").cloned().unwrap_or(Value::Null),
            "departmentId": c.get("departmentId").cloned().unwrap_or(Value::Null),
            "rank": c.get("rank").cloned().unwrap_or(Value::Null),
            "rankSince": c.get("rankSince").cloned().unwrap_or(Value::Null),
            "targetRank": target_rank,
            "ruleKey": c.get("ruleKey").cloned().unwrap_or(Value::Null),
            "state": state,
            "metOn": c.get("metOn").cloned().unwrap_or(Value::Null),
            "missing": c.get("missing").cloned().unwrap_or_else(|| json!([])),
            "decision": decision,
            "comment": comment,
        }));
    }
    let manual: Vec<Value> = previous
        .iter()
        .filter(|e| {
            str_of(e, "state").as_deref() == Some("manual")
                && !evaluated.iter().any(|x| str_of(x, "personId") == str_of(e, "personId"))
        })
        .cloned()
        .collect();
    evaluated.extend(manual);
    evaluated.sort_by(by_name);
    Ok(evaluated)
}

/// A list as the user may see it (Nest `list`): the entries of the departments the user may read, excluded persons in
/// a draft.
pub(crate) async fn list_for_user(auth: &AuthState, user: &AuthedUser, id: Uuid) -> ApiResult<Value> {
    let mut conn = auth.db.pool.acquire().await?;
    let row = fresh_list(&mut conn, id).await?;
    drop(conn);
    let restricted = restricted_ids(&auth.db.pool).await?;
    let str_of = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
    let entries: Vec<Value> = row
        .entries
        .iter()
        .filter(|e| !str_of(e, "personId").is_some_and(|p| restricted.contains(&p)))
        .filter(|e| is_brigade(user, READ) || can_dept(user, READ, str_of(e, "departmentId").as_deref()))
        .cloned()
        .collect();
    let excluded: Vec<Value> = if row.status == "draft" {
        let sees_exclusions = AuthState::can(user, EXCLUDE);
        candidates_inner(auth, &row.reference_date)
            .await?
            .into_iter()
            .filter(|c| {
                is_brigade(user, READ)
                    || str_of(c, "departmentId").is_some_and(|d| can_in(user, READ, &d))
            })
            .filter(|c| {
                str_of(c, "state").as_deref() == Some("excluded")
                    && str_of(c, "ruleState").as_deref() != Some("missing")
                    && !c.get("targetRank").is_none_or(Value::is_null)
            })
            .map(|c| {
                let exclusion = c.get("exclusion").filter(|e| !e.is_null()).map(|e| {
                    json!({
                        "from": e.get("from").cloned().unwrap_or(Value::Null),
                        "until": e.get("until").cloned().unwrap_or(Value::Null),
                        "reason": e.get("reason").cloned().unwrap_or(Value::Null),
                    })
                });
                json!({
                    "personId": c.get("personId").cloned().unwrap_or(Value::Null),
                    "firstName": c.get("firstName").cloned().unwrap_or(Value::Null),
                    "lastName": c.get("lastName").cloned().unwrap_or(Value::Null),
                    "departmentId": c.get("departmentId").cloned().unwrap_or(Value::Null),
                    "rank": c.get("rank").cloned().unwrap_or(Value::Null),
                    "targetRank": c.get("targetRank").cloned().unwrap_or(Value::Null),
                    "exclusion": if sees_exclusions { exclusion.unwrap_or(Value::Null) } else { Value::Null },
                })
            })
            .collect()
    } else {
        vec![]
    };
    let mut dto = row.dto();
    dto["entries"] = Value::Array(entries);
    dto["excluded"] = Value::Array(excluded);
    Ok(dto)
}

// ----- bodies -----

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListBody {
    title: String,
    reference_date: String,
    effective_date: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    version: Option<i32>,
}

struct ListFields {
    title: String,
    reference_date: String,
    effective_date: String,
    notes: String,
    version: Option<i32>,
}

/// `ListInput`: title 1–200 characters (trimmed), both dates, notes up to 2000 characters.
fn list_fields(body: ListBody) -> ApiResult<ListFields> {
    let title = text("title", &body.title, 200)?;
    if title.is_empty() {
        return Err(invalid("title", "Too small: expected string to have >=1 characters"));
    }
    pattern_date("referenceDate", &body.reference_date)?;
    pattern_date("effectiveDate", &body.effective_date)?;
    if body.notes.chars().count() > 2000 {
        return Err(invalid("notes", "Too big: expected string to have <=2000 characters"));
    }
    Ok(ListFields {
        title,
        reference_date: body.reference_date,
        effective_date: body.effective_date,
        notes: body.notes,
        version: body.version,
    })
}

#[derive(Deserialize)]
struct VersionBody {
    #[serde(default)]
    version: Option<i32>,
}

// ----- lists -----

async fn create_list(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, DECIDE).await?;
    let input = list_fields(parse_body(body)?)?;
    if input.effective_date < input.reference_date {
        return Err(bad("promotions.effectiveBeforeReference"));
    }
    // Lists are created brigade-wide (DECIDE is a brigade permission), so all candidates are included.
    let entries = evaluate_entries(&auth, &input.reference_date, &[]).await?;
    let actor = HistoryActor::from(&user);
    let id = Uuid::now_v7();
    let mut tx = auth.db.pool.begin().await?;
    sqlx::query(
        r#"insert into promotions.promotion_list
           (id, title, reference_date, effective_date, status, entries, notes, created_at, version)
           values ($1, $2, $3, $4, 'draft', $5, $6, now(), 1)"#,
    )
    .bind(id)
    .bind(&input.title)
    .bind(&input.reference_date)
    .bind(&input.effective_date)
    .bind(Value::Array(entries))
    .bind(&input.notes)
    .execute(&mut *tx)
    .await?;
    history::record_created_skipping(&mut tx, &actor, LIST, id, None, &[], LIST_CREATE_SKIP).await?;
    let dto = fresh_list(&mut tx, id).await?.dto();
    tx.commit().await?;
    created(dto)
}

async fn update_list(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, DECIDE).await?;
    let input = list_fields(parse_body(body)?)?;
    let version = required_version(input.version)?;
    let id = list_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let list = load_draft(&mut tx, id, version).await?;
    if input.effective_date < input.reference_date {
        return Err(bad("promotions.effectiveBeforeReference"));
    }
    let before = history::load_fields(&mut tx, LIST, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update promotions.promotion_list
           set title = $2, reference_date = $3, effective_date = $4, notes = $5 where id = $1"#,
    )
    .bind(id)
    .bind(&input.title)
    .bind(&input.reference_date)
    .bind(&input.effective_date)
    .bind(&input.notes)
    .execute(&mut *tx)
    .await?;
    if list.reference_date != input.reference_date {
        let entries = evaluate_entries(&auth, &input.reference_date, &list.entries).await?;
        save_entries(&mut tx, id, &entries).await?;
    }
    finish_update(&mut tx, &actor, LIST, id, &before).await?;
    let dto = fresh_list(&mut tx, id).await?.dto();
    tx.commit().await?;
    ok(dto)
}

/// Re-evaluates a draft list, e.g. after new course results; decisions and comments are kept.
async fn refresh_list(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, DECIDE).await?;
    let input: VersionBody = parse_body(body)?;
    let version = required_version(input.version)?;
    let id = list_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let list = load_draft(&mut tx, id, version).await?;
    let before = history::load_fields(&mut tx, LIST, id, &[], &[]).await?.unwrap_or_default();
    let entries = evaluate_entries(&auth, &list.reference_date, &list.entries).await?;
    save_entries(&mut tx, id, &entries).await?;
    finish_update(&mut tx, &actor, LIST, id, &before).await?;
    let dto = fresh_list(&mut tx, id).await?.dto();
    tx.commit().await?;
    ok(dto)
}

async fn remove_list(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = authorize(&auth, &jar, &headers, DECIDE).await?;
    let id = list_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let list = load_list(&mut tx, id).await?;
    if list.status == "executed" {
        return Err(conflict("promotions.executed"));
    }
    sqlx::query("delete from promotions.promotion_list where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    history::record_deleted(&mut tx, &actor, LIST, id, None).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ----- entries -----

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EntryBody {
    decision: String,
    #[serde(default)]
    comment: String,
    #[serde(default)]
    version: Option<i32>,
}

/// Decision on an entry; department commanders propose for their departments, the commander for all.
async fn update_entry(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, person_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, READ).await?;
    let input: EntryBody = parse_body(body)?;
    if !["promote", "defer", "reject"].contains(&input.decision.as_str()) {
        return Err(invalid("decision", "Invalid option: expected one of \"promote\"|\"defer\"|\"reject\""));
    }
    if input.comment.chars().count() > 1000 {
        return Err(invalid("comment", "Too big: expected string to have <=1000 characters"));
    }
    let version = required_version(input.version)?;
    let id = list_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let list = load_draft(&mut tx, id, version).await?;
    let mut entries = list.entries.clone();
    let entry = entries
        .iter_mut()
        .find(|e| e.get("personId").and_then(Value::as_str) == Some(person_id.as_str()))
        .ok_or_else(not_found)?;
    let department = entry.get("departmentId").and_then(Value::as_str).map(str::to_string);
    if !AuthState::can(&user, DECIDE) && !can_dept(&user, PROPOSE, department.as_deref()) {
        return Err(forbidden(PROPOSE));
    }
    if input.decision == "reject" && input.comment.trim().is_empty() {
        return Err(bad("promotions.reasonRequired"));
    }
    entry["decision"] = json!(input.decision);
    entry["comment"] = json!(input.comment);
    let before = history::load_fields(&mut tx, LIST, id, &[], &[]).await?.unwrap_or_default();
    save_entries(&mut tx, id, &entries).await?;
    finish_update(&mut tx, &actor, LIST, id, &before).await?;
    tx.commit().await?;
    ok(list_for_user(&auth, &user, id).await?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManualBody {
    person_id: String,
    target_rank: String,
    comment: String,
    #[serde(default)]
    version: Option<i32>,
}

/// A promotion outside the rules, with reason.
async fn add_manual(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, DECIDE).await?;
    let input: ManualBody = parse_body(body)?;
    let person_id = parse_uuid("personId", &input.person_id)?;
    if input.target_rank.is_empty() {
        return Err(invalid("targetRank", "Too small: expected string to have >=1 characters"));
    }
    let comment = text("comment", &input.comment, 1000)?;
    if comment.is_empty() {
        return Err(invalid("comment", "Too small: expected string to have >=1 characters"));
    }
    let version = required_version(input.version)?;
    let id = list_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let list = load_draft(&mut tx, id, version).await?;
    if list
        .entries
        .iter()
        .any(|e| e.get("personId").and_then(Value::as_str) == Some(person_id.to_string().as_str()))
    {
        return Err(conflict("promotions.alreadyListed"));
    }
    let career = load_career(&mut tx, person_id).await?.ok_or_else(not_found)?;
    if is_restricted(&auth.db.pool, &person_id.to_string()).await? {
        return Err(not_found());
    }
    let order = rank_order(&auth).await?;
    let position = |rank: &str| order.iter().position(|r| r == rank).map(|i| i as i64).unwrap_or(-1);
    let target = position(&input.target_rank);
    if target < 0 || target <= position(career.rank.as_deref().unwrap_or("")) {
        return Err(bad("promotions.rankNotHigher"));
    }
    let entry = json!({
        "personId": career.id.to_string(),
        "firstName": career.first_name,
        "lastName": career.last_name,
        "departmentId": career.primary_department_id,
        "rank": career.rank,
        "rankSince": career.rank_since,
        "targetRank": input.target_rank,
        "ruleKey": null,
        "state": "manual",
        "metOn": null,
        "missing": [],
        "decision": "promote",
        "comment": comment,
    });
    let mut entries = list.entries.clone();
    entries.push(entry);
    entries.sort_by(by_name);
    let before = history::load_fields(&mut tx, LIST, id, &[], &[]).await?.unwrap_or_default();
    save_entries(&mut tx, id, &entries).await?;
    finish_update(&mut tx, &actor, LIST, id, &before).await?;
    let dto = fresh_list(&mut tx, id).await?.dto();
    tx.commit().await?;
    created(dto)
}

#[derive(Deserialize)]
struct VersionQuery {
    version: Option<String>,
}

async fn remove_manual(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, person_id)): Path<(String, String)>,
    Query(query): Query<VersionQuery>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, DECIDE).await?;
    let id = list_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let list = load_list(&mut tx, id).await?;
    // `Number(version)` of Nest: anything but a whole number never matches.
    let expected = query.version.as_deref().and_then(|v| v.trim().parse::<i32>().ok());
    match expected {
        Some(expected) => assert_version(list.version, Some(expected))?,
        None => {
            return Err(ForgaError::conflict("conflict.stale")
                .with_params(json!({ "current": list.version, "expected": null })))
        }
    }
    if list.status != "draft" {
        return Err(conflict("promotions.notDraft"));
    }
    let is_manual = |e: &Value| {
        e.get("personId").and_then(Value::as_str) == Some(person_id.as_str())
            && e.get("state").and_then(Value::as_str) == Some("manual")
    };
    if !list.entries.iter().any(is_manual) {
        return Err(not_found());
    }
    let entries: Vec<Value> = list
        .entries
        .iter()
        .filter(|e| e.get("personId").and_then(Value::as_str) != Some(person_id.as_str()))
        .cloned()
        .collect();
    let before = history::load_fields(&mut tx, LIST, id, &[], &[]).await?.unwrap_or_default();
    save_entries(&mut tx, id, &entries).await?;
    finish_update(&mut tx, &actor, LIST, id, &before).await?;
    let dto = fresh_list(&mut tx, id).await?.dto();
    tx.commit().await?;
    ok(dto)
}

// ----- decision and execution -----

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DecideBody {
    decided_on: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    version: Option<i32>,
}

fn promoted(entries: &[Value]) -> Vec<&Value> {
    entries
        .iter()
        .filter(|e| e.get("decision").and_then(Value::as_str) == Some("promote"))
        .collect()
}

/// Records the decision (after hearing the committee); the list is then fixed.
async fn decide(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, DECIDE).await?;
    let input: DecideBody = parse_body(body)?;
    pattern_date("decidedOn", &input.decided_on)?;
    if input.notes.chars().count() > 2000 {
        return Err(invalid("notes", "Too big: expected string to have <=2000 characters"));
    }
    let version = required_version(input.version)?;
    let id = list_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let list = load_draft(&mut tx, id, version).await?;
    let promote = promoted(&list.entries);
    if promote.is_empty() {
        return Err(bad("promotions.nothingToPromote"));
    }
    let details = json!({
        "listId": list.id.to_string(),
        "title": list.title,
        "decidedOn": input.decided_on,
        "promote": promote
            .iter()
            .map(|e| json!({ "personId": e.get("personId"), "rank": e.get("targetRank") }))
            .collect::<Vec<_>>(),
    });
    let notes = if input.notes.is_empty() { list.notes.clone() } else { input.notes.clone() };
    let before = history::load_fields(&mut tx, LIST, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update promotions.promotion_list
           set status = 'decided', decided_on = $2, decided_by = $3, notes = $4 where id = $1"#,
    )
    .bind(id)
    .bind(&input.decided_on)
    .bind(&user.display_name)
    .bind(&notes)
    .execute(&mut *tx)
    .await?;
    finish_update(&mut tx, &actor, LIST, id, &before).await?;
    let dto = fresh_list(&mut tx, id).await?.dto();
    tx.commit().await?;
    audit(&auth.db.pool, &user, "promotions.list-decided", details).await?;
    ok(dto)
}

async fn reopen(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, DECIDE).await?;
    let input: VersionBody = parse_body(body)?;
    let version = required_version(input.version)?;
    let id = list_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let list = load_list(&mut tx, id).await?;
    assert_version(list.version, Some(version))?;
    if list.status != "decided" {
        return Err(conflict("promotions.notDecided"));
    }
    let before = history::load_fields(&mut tx, LIST, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        "update promotions.promotion_list set status = 'draft', decided_on = null, decided_by = null where id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    finish_update(&mut tx, &actor, LIST, id, &before).await?;
    let dto = fresh_list(&mut tx, id).await?.dto();
    tx.commit().await?;
    ok(dto)
}

/// Enters the promotions in the person files on the effective date. Refused if a person's rank changed since the list
/// was evaluated (then refresh the list).
async fn execute(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, DECIDE).await?;
    let input: VersionBody = parse_body(body)?;
    let version = required_version(input.version)?;
    let id = list_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let list = load_list(&mut tx, id).await?;
    assert_version(list.version, Some(version))?;
    if list.status != "decided" {
        return Err(conflict("promotions.notDecided"));
    }
    let promote: Vec<Value> = promoted(&list.entries).into_iter().cloned().collect();
    let mut changed: Vec<String> = Vec::new();
    for entry in &promote {
        let person = entry
            .get("personId")
            .and_then(Value::as_str)
            .and_then(|p| Uuid::parse_str(p).ok());
        let career = match person {
            Some(person) => load_career(&mut tx, person).await?,
            None => None,
        };
        let entry_rank = entry.get("rank").and_then(Value::as_str);
        if career.as_ref().is_none_or(|c| c.rank.as_deref() != entry_rank) {
            let name = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or("").to_string();
            changed.push(format!("{} {}", name("firstName"), name("lastName")));
        }
    }
    if !changed.is_empty() {
        return Err(ForgaError::conflict("promotions.rankChanged").with_params(json!({ "names": changed.join(", ") })));
    }
    let before = history::load_fields(&mut tx, LIST, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query("update promotions.promotion_list set status = 'executed', executed_at = now() where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    finish_update(&mut tx, &actor, LIST, id, &before).await?;
    for entry in &promote {
        let person = entry
            .get("personId")
            .and_then(Value::as_str)
            .and_then(|p| Uuid::parse_str(p).ok())
            .ok_or_else(not_found)?;
        let rank_id = Uuid::now_v7();
        sqlx::query(
            r#"insert into masterdata.rank_assignment (id, person_id, rank, since, notes)
               values ($1, $2, $3, $4::date, $5)"#,
        )
        .bind(rank_id)
        .bind(person)
        .bind(entry.get("targetRank").and_then(Value::as_str).unwrap_or(""))
        .bind(&list.effective_date)
        .bind(&list.title)
        .execute(&mut *tx)
        .await?;
        history::record_created(
            &mut tx,
            &actor,
            RANK_ASSIGNMENT,
            rank_id,
            Some(HistoryParent::new(PERSON, person)),
            &[("personId", "person")],
        )
        .await?;
    }
    let dto = fresh_list(&mut tx, id).await?.dto();
    tx.commit().await?;
    let promotions: Vec<Value> = promote
        .iter()
        .map(|e| json!({ "personId": e.get("personId"), "rank": e.get("targetRank") }))
        .collect();
    audit(
        &auth.db.pool,
        &user,
        "promotions.list-executed",
        json!({
            "listId": list.id.to_string(),
            "title": list.title,
            "effectiveDate": list.effective_date,
            "promotions": promotions,
        }),
    )
    .await?;
    // Nest `PROMOTIONS_EVENTS.executed` / `PromotionsExecutedEvent` after successful flush.
    events::publish(
        &EventContext::from(&auth),
        names::PROMOTIONS_LIST_EXECUTED,
        json!({
            "listId": list.id.to_string(),
            "effectiveDate": list.effective_date,
            "promotions": promotions,
        }),
    )
    .await;
    ok(dto)
}

// ----- exclusions -----

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExclusionBody {
    person_id: String,
    from: String,
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    target_rank: Option<String>,
    reason: String,
    #[serde(default)]
    version: Option<i32>,
}

struct ExclusionFields {
    person_id: String,
    from: String,
    until: Option<String>,
    target_rank: Option<String>,
    reason: String,
    version: Option<i32>,
}

/// `ExclusionInput`.
fn exclusion_fields(body: ExclusionBody) -> ApiResult<ExclusionFields> {
    parse_uuid("personId", &body.person_id)?;
    iso_date("from", &body.from)?;
    if let Some(until) = &body.until {
        iso_date("until", until)?;
    }
    if body.target_rank.as_deref().is_some_and(str::is_empty) {
        return Err(invalid("targetRank", "Too small: expected string to have >=1 characters"));
    }
    let reason = text("reason", &body.reason, 1000)?;
    if reason.is_empty() {
        return Err(invalid("reason", "Too small: expected string to have >=1 characters"));
    }
    Ok(ExclusionFields {
        person_id: body.person_id,
        from: body.from,
        until: body.until,
        target_rank: body.target_rank,
        reason,
        version: body.version,
    })
}

/// Nest `toExclusion`; names of an unknown person are empty.
async fn exclusion_dto(conn: &mut PgConnection, id: Uuid) -> ApiResult<Value> {
    let row = sqlx::query(
        r#"select e.id, e.person_id, e."from", e.until, e.target_rank, e.reason, e.created_by, e.version,
                  p.first_name, p.last_name
           from promotions.exclusion e
           left join masterdata.person p on p.id::text = e.person_id
           where e.id = $1"#,
    )
    .bind(id)
    .fetch_optional(conn)
    .await?
    .ok_or_else(not_found)?;
    Ok(json!({
        "id": row.get::<Uuid, _>("id").to_string(),
        "personId": row.get::<String, _>("person_id"),
        "firstName": row.get::<Option<String>, _>("first_name").unwrap_or_default(),
        "lastName": row.get::<Option<String>, _>("last_name").unwrap_or_default(),
        "from": row.get::<String, _>("from"),
        "until": row.get::<Option<String>, _>("until"),
        "targetRank": row.get::<Option<String>, _>("target_rank"),
        "reason": row.get::<String, _>("reason"),
        "createdBy": row.get::<String, _>("created_by"),
        "version": row.get::<i32, _>("version"),
    }))
}

async fn create_exclusion(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, EXCLUDE).await?;
    let input = exclusion_fields(parse_body(body)?)?;
    if input.until.as_deref().is_some_and(|until| until < input.from.as_str()) {
        return Err(bad("promotions.untilBeforeFrom"));
    }
    let person = parse_uuid("personId", &input.person_id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let known: bool = sqlx::query_scalar("select exists(select 1 from masterdata.person where id = $1)")
        .bind(person)
        .fetch_one(&mut *tx)
        .await?;
    if !known {
        return Err(not_found());
    }
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into promotions.exclusion (id, person_id, "from", until, target_rank, reason, created_by, created_at, version)
           values ($1, $2, $3, $4, $5, $6, $7, now(), 1)"#,
    )
    .bind(id)
    .bind(&input.person_id)
    .bind(&input.from)
    .bind(&input.until)
    .bind(&input.target_rank)
    .bind(&input.reason)
    .bind(&user.display_name)
    .execute(&mut *tx)
    .await?;
    history::record_created(&mut tx, &actor, EXCLUSION, id, None, &[]).await?;
    let dto = exclusion_dto(&mut tx, id).await?;
    tx.commit().await?;
    created(dto)
}

async fn update_exclusion(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, EXCLUDE).await?;
    let input = exclusion_fields(parse_body(body)?)?;
    let version = required_version(input.version)?;
    if input.until.as_deref().is_some_and(|until| until < input.from.as_str()) {
        return Err(bad("promotions.untilBeforeFrom"));
    }
    let id = list_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let current: i32 = sqlx::query_scalar("select version from promotions.exclusion where id = $1 for update")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    assert_version(current, Some(version))?;
    let before = history::load_fields(&mut tx, EXCLUSION, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update promotions.exclusion set "from" = $2, until = $3, target_rank = $4, reason = $5 where id = $1"#,
    )
    .bind(id)
    .bind(&input.from)
    .bind(&input.until)
    .bind(&input.target_rank)
    .bind(&input.reason)
    .execute(&mut *tx)
    .await?;
    finish_update(&mut tx, &actor, EXCLUSION, id, &before).await?;
    let dto = exclusion_dto(&mut tx, id).await?;
    tx.commit().await?;
    ok(dto)
}

async fn remove_exclusion(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = authorize(&auth, &jar, &headers, EXCLUDE).await?;
    let id = list_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let found: Option<Uuid> = sqlx::query_scalar("select id from promotions.exclusion where id = $1 for update")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    if found.is_none() {
        return Err(not_found());
    }
    sqlx::query("delete from promotions.exclusion where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    history::record_deleted(&mut tx, &actor, EXCLUSION, id, None).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
