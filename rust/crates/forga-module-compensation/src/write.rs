//! Compensation write routes (Nest `ItemsController` / `ItemsService`, `FunctionsController` / `FunctionsService`):
//! manual items, amounts of items, function holders and the generation of the function allowances.
//!
//! Every change runs in one transaction and writes `core.history` entries for the historized entities (run, item,
//! function holder) with `forga_core::history`. The runs live in `runs`.
//!
//! The event subscribers of Nest live in `events` (`fromIncident` / `fromTraining` / `fromDuty` / `fromCourse`
//! and the withdrawals on unlock / reopen / revoke); the shared `apply_items` they use is here.

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, Utc};
use forga_core::access::{can_in, forbidden, grant, Grant};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor};
use forga_core::validate::{berlin_today, check_date, invalid, parse_body};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

pub(crate) const READ: &str = "compensation.read";
pub(crate) const RUNS: &str = "compensation.runs";
pub(crate) const MANUAL: &str = "compensation.items.manual";

pub(crate) const ITEM: &str = "compensation.item";
pub(crate) const RUN: &str = "compensation.run";
pub(crate) const HOLDER: &str = "compensation.function_holder";

/// Foreign keys of relations are named after the relation in the history (`runId` → `run`).
pub(crate) const ITEM_RENAMES: &[(&str, &str)] = &[("runId", "run")];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/compensation/items", post(create_item))
        .route("/api/compensation/items/amounts", put(set_amounts))
        .route("/api/compensation/items/{id}/amount", put(set_amount))
        .route("/api/compensation/items/{id}", axum::routing::delete(remove_item))
        .route("/api/compensation/functions", post(create_holder))
        .route("/api/compensation/functions/generate", post(generate))
        .route("/api/compensation/functions/year", get(year_rows))
        .route("/api/compensation/functions/remove-generated", post(remove_generated))
        .route(
            "/api/compensation/functions/{id}",
            put(update_holder).delete(remove_holder),
        )
        .with_state(auth)
}

// ----- helpers -----

pub(crate) type Reply = ApiResult<(StatusCode, Json<Value>)>;

pub(crate) fn reply(status: StatusCode, value: Value) -> Reply {
    Ok((status, Json(value)))
}

pub(crate) fn bad(code: &str, params: Value) -> ForgaError {
    ForgaError::bad_request(code).with_params(params)
}

pub(crate) fn conflict(code: &str, params: Value) -> ForgaError {
    ForgaError::conflict(code).with_params(params)
}

/// CSRF, session and the permission held anywhere (Nest `@RequirePermissions`).
pub(crate) async fn authorize(
    auth: &AuthState,
    jar: &CookieJar,
    headers: &HeaderMap,
    permission: &str,
) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    require_permission(auth, &user, permission).await?;
    Ok(user)
}

pub(crate) fn parse_id(id: &str) -> ApiResult<Uuid> {
    Uuid::parse_str(id).map_err(|_| ForgaError::not_found())
}

pub(crate) fn iso(at: Option<DateTime<Utc>>) -> Value {
    at.map_or(Value::Null, |t| json!(t.to_rfc3339_opts(SecondsFormat::Millis, true)))
}

pub(crate) fn round2(n: f64) -> f64 {
    (n * 100.0).round() / 100.0
}

/// `z.uuid()`: the canonical 36-character form.
fn check_uuid(path: &str, value: &str) -> ApiResult<()> {
    if value.len() == 36 && Uuid::parse_str(value).is_ok() {
        Ok(())
    } else {
        Err(invalid(path, "Invalid UUID"))
    }
}

/// `z.number().multipleOf(0.01)` with an optional minimum.
fn check_money(path: &str, value: f64, min: Option<f64>) -> ApiResult<()> {
    let cents = value * 100.0;
    if !value.is_finite() || (cents - cents.round()).abs() > 1e-6 {
        return Err(invalid(path, "Invalid number: must be a multiple of 0.01"));
    }
    if let Some(min) = min {
        if value < min {
            return Err(invalid(path, &format!("Too small: expected number to be >={min}")));
        }
    }
    Ok(())
}

fn one_of(path: &str, value: &str, options: &[&str]) -> ApiResult<()> {
    if options.contains(&value) {
        Ok(())
    } else {
        let list = options.iter().map(|o| format!("\"{o}\"")).collect::<Vec<_>>().join("|");
        Err(invalid(path, &format!("Invalid option: expected one of {list}")))
    }
}

const KINDS: &[&str] = &["compensation", "loss-of-earnings", "flat-rate", "expenses"];

// ----- settings -----

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Allowance {
    pub key: String,
    pub name: Value,
    pub amount: f64,
    pub max_holders: Option<i64>,
    pub office: Option<String>,
    pub department_ids: Vec<String>,
}

impl Default for Allowance {
    fn default() -> Self {
        Self {
            key: String::new(),
            name: json!({}),
            amount: 0.0,
            max_holders: None,
            office: None,
            department_ids: vec![],
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Refreshment {
    pub after_hours: f64,
    pub amount: Option<f64>,
}

impl Default for Refreshment {
    fn default() -> Self {
        Self {
            after_hours: 4.0,
            amount: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct HouseholdRate {
    pub valid_from: String,
    pub amount: f64,
}

impl Default for HouseholdRate {
    fn default() -> Self {
        Self {
            valid_from: String::new(),
            amount: 0.0,
        }
    }
}

/// Hourly rate of a session kind (`trainingRates` of the statute).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct TrainingRate {
    pub kind: String,
    pub valid_from: String,
    pub amount: f64,
}

impl Default for TrainingRate {
    fn default() -> Self {
        Self {
            kind: String::new(),
            valid_from: String::new(),
            amount: 0.0,
        }
    }
}

/// Flat rate for a passed course (`courseAllowances` of the statute).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct CourseAllowance {
    pub course: String,
    pub valid_from: String,
    pub amount: f64,
}

impl Default for CourseAllowance {
    fn default() -> Self {
        Self {
            course: String::new(),
            valid_from: String::new(),
            amount: 0.0,
        }
    }
}

/// Debtor account for SEPA credit transfers (`compensation.general.payer`).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Payer {
    pub name: String,
    pub iban: String,
    pub bic: String,
}

/// The parts of `compensation.general` the write routes use (defaults of `CompensationSettings`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Config {
    pub function_allowances: Vec<Allowance>,
    pub function_split: String,
    pub factual_approval: bool,
    pub transfer_purpose: String,
    pub refreshment: Refreshment,
    pub multi_day_after_days: i64,
    pub household_rates: Vec<HouseholdRate>,
    pub training_rates: Vec<TrainingRate>,
    pub training_rounding: String,
    pub paid_statuses: Vec<String>,
    pub course_allowances: Vec<CourseAllowance>,
    pub max_per_day: Option<f64>,
    pub max_per_service: Option<f64>,
    pub duty_officer_report_paid: bool,
    pub payer: Payer,
    /// Payout export profiles (`exportProfiles`); the built-in profile while nothing is saved.
    pub export_profiles: Vec<forga_core::export_profiles::Profile>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            function_allowances: vec![],
            function_split: "by-months".into(),
            factual_approval: false,
            transfer_purpose: "Entschädigung Feuerwehr {period}".into(),
            refreshment: Refreshment::default(),
            multi_day_after_days: 2,
            household_rates: vec![],
            training_rates: vec![],
            training_rounding: "started-hour".into(),
            paid_statuses: vec!["active".into(), "probation".into()],
            course_allowances: vec![],
            max_per_day: None,
            max_per_service: None,
            duty_officer_report_paid: true,
            payer: Payer::default(),
            export_profiles: serde_json::from_value(forga_core::settings_defaults::default_payout_export_profiles())
                .unwrap_or_default(),
        }
    }
}

pub(crate) async fn load_config(conn: &mut PgConnection) -> ApiResult<Config> {
    let value: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'compensation.general'")
        .fetch_optional(conn)
        .await?;
    Ok(value.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default())
}

// ----- persons (masterdata, read directly) -----

pub(crate) async fn person_exists(conn: &mut PgConnection, person_id: &str) -> ApiResult<bool> {
    let Ok(id) = Uuid::parse_str(person_id) else { return Ok(false) };
    Ok(sqlx::query_scalar("select exists(select 1 from masterdata.person where id = $1)")
        .bind(id)
        .fetch_one(conn)
        .await?)
}

/// Primary department of the persons today (current memberships, the primary one first, else the earliest).
pub(crate) async fn primary_departments(
    conn: &mut PgConnection,
    person_ids: &[String],
) -> ApiResult<HashMap<String, String>> {
    primary_departments_on(conn, person_ids, &berlin_today()).await
}

/// Primary department of the persons on a day (`YYYY-MM-DD`), e.g. the alarm day of an incident.
pub(crate) async fn primary_departments_on(
    conn: &mut PgConnection,
    person_ids: &[String],
    day: &str,
) -> ApiResult<HashMap<String, String>> {
    let ids: Vec<Uuid> = person_ids.iter().filter_map(|p| Uuid::parse_str(p).ok()).collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        r#"select person_id::text as person_id, department_id::text as department_id
           from masterdata.membership
           where person_id = any($1) and "from" <= $2::date and ("to" is null or "to" >= $2::date)
           order by "primary" desc, "from" asc"#,
    )
    .bind(&ids)
    .bind(day)
    .fetch_all(conn)
    .await?;
    let mut out = HashMap::new();
    for r in rows {
        out.entry(r.get::<String, _>("person_id"))
            .or_insert_with(|| r.get::<String, _>("department_id"));
    }
    Ok(out)
}

/// Persons whose processing is restricted (Art. 18); empty while privacy is inactive.
async fn restricted_ids(pool: &sqlx::PgPool, person_ids: &[String]) -> ApiResult<HashSet<String>> {
    forga_core::privacy::restricted_ids(pool, Some(person_ids)).await
}

/// Is the processing of the person restricted (Art. 18)? False while privacy is inactive.
pub(crate) async fn is_restricted(pool: &sqlx::PgPool, person_id: &str) -> ApiResult<bool> {
    forga_core::privacy::is_restricted(pool, person_id).await
}

/// Nest `assertNotRestricted`: restricted persons open only with `privacy.manage` (or its step-up).
pub(crate) async fn assert_not_restricted(auth: &AuthState, user: &AuthedUser, person_id: &str) -> ApiResult<()> {
    if !is_restricted(&auth.db.pool, person_id).await? || AuthState::can(user, "privacy.manage") {
        return Ok(());
    }
    if auth.step_up_blocks(user, "privacy.manage").await? {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled));
    }
    Err(ForgaError::new(StatusCode::FORBIDDEN, "privacy.processingRestricted"))
}

/// Nest `ItemsService.canReadPerson`: brigade `compensation.read` / `compensation.runs`, else a shared department.
pub(crate) async fn can_read_person(conn: &mut PgConnection, user: &AuthedUser, person_id: &str) -> ApiResult<bool> {
    if grant(user, READ) == Some(Grant::Brigade) || grant(user, RUNS) == Some(Grant::Brigade) {
        return Ok(true);
    }
    let Ok(id) = Uuid::parse_str(person_id) else {
        return Ok(false);
    };
    let exists: bool = sqlx::query_scalar("select exists(select 1 from masterdata.person where id = $1)")
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    if !exists {
        return Ok(false);
    }
    let day = berlin_today();
    let departments: Vec<String> = sqlx::query_scalar(
        r#"select department_id::text from masterdata.membership
           where person_id = $1 and "from" <= $2::date and ("to" is null or "to" >= $2::date)"#,
    )
    .bind(id)
    .bind(&day)
    .fetch_all(conn)
    .await?;
    Ok(departments.iter().any(|d| can_in(user, READ, d)))
}

/// Person IDs visible under Nest `ItemsService.visibleFilter` for `compensation.read`.
/// Outer `None`: no grant (empty list). Inner `None`: brigade-wide. Inner `Some`: department members only.
pub(crate) async fn visible_person_ids(pool: &PgPool, user: &AuthedUser) -> ApiResult<Option<Option<Vec<String>>>> {
    match grant(user, READ) {
        None => Ok(None),
        Some(Grant::Brigade) => Ok(Some(None)),
        Some(Grant::Departments(departments)) => {
            if departments.is_empty() {
                return Ok(Some(Some(vec![])));
            }
            let day = berlin_today();
            let ids: Vec<Uuid> = departments.iter().filter_map(|d| Uuid::parse_str(d).ok()).collect();
            // Nest `membersOn` (without `includeRestricted`) leaves Art.-18 persons out while privacy is active.
            let members: Vec<String> = sqlx::query_scalar(
                r#"select distinct m.person_id::text
                   from masterdata.membership m
                   where m.department_id = any($1)
                     and m."from" <= $2::date and (m."to" is null or m."to" >= $2::date)
                   order by 1"#,
            )
            .bind(&ids)
            .bind(&day)
            .fetch_all(pool)
            .await?;
            let restricted = restricted_ids(pool, &members).await.unwrap_or_default();
            Ok(Some(Some(members.into_iter().filter(|id| !restricted.contains(id)).collect())))
        }
    }
}

// ----- audit -----

/// Nest `Audit.log`: written immediately, independent of the change's transaction.
pub(crate) async fn audit(pool: &PgPool, user: &AuthedUser, action: &str, details: Value) -> ApiResult<()> {
    forga_core::auth::audit_for(pool, user, action, details).await
}

// ----- items -----

/// One item with the status of its run.
#[derive(Debug, Clone)]
pub(crate) struct ItemRec {
    pub id: Uuid,
    pub person_id: String,
    pub department_id: Option<String>,
    pub source: String,
    pub source_id: Option<String>,
    pub label: String,
    pub kind: String,
    pub date: String,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub hours: Option<f64>,
    pub rate: Option<f64>,
    pub amount: Option<f64>,
    pub working_hours: bool,
    pub correction: bool,
    pub reason: String,
    pub run_id: Option<Uuid>,
    pub deferred_from: Option<String>,
    pub version: i32,
    pub run_status: Option<String>,
}

pub(crate) const ITEM_SELECT: &str = r#"select i.id, i.person_id, i.department_id, i.source, i.source_id, i.label, i.kind,
       i.date, i."from", i."to", i.hours, i.rate::float8 as rate, i.amount::float8 as amount, i.working_hours,
       i.correction, i.reason, i.run_id, i.deferred_from, i.version, r.status as run_status
    from compensation.item i left join compensation.run r on r.id = i.run_id"#;

pub(crate) fn item_rec(r: &PgRow) -> ItemRec {
    ItemRec {
        id: r.get("id"),
        person_id: r.get("person_id"),
        department_id: r.get("department_id"),
        source: r.get("source"),
        source_id: r.get("source_id"),
        label: r.get("label"),
        kind: r.get("kind"),
        date: r.get("date"),
        from: r.get("from"),
        to: r.get("to"),
        hours: r.get("hours"),
        rate: r.get("rate"),
        amount: r.get("amount"),
        working_hours: r.get("working_hours"),
        correction: r.get("correction"),
        reason: r.get("reason"),
        run_id: r.get("run_id"),
        deferred_from: r.get("deferred_from"),
        version: r.get("version"),
        run_status: r.get("run_status"),
    }
}

pub(crate) fn item_dto(i: &ItemRec) -> Value {
    json!({
        "id": i.id.to_string(),
        "personId": i.person_id,
        "departmentId": i.department_id,
        "source": i.source,
        "sourceId": i.source_id,
        "label": i.label,
        "kind": i.kind,
        "date": i.date,
        "from": iso(i.from),
        "to": iso(i.to),
        "hours": i.hours,
        "rate": i.rate,
        "amount": i.amount,
        "workingHours": i.working_hours,
        "correction": i.correction,
        "reason": i.reason,
        "runId": i.run_id.map(|u| u.to_string()),
        "deferredFrom": i.deferred_from,
        "version": i.version,
    })
}

/// An item is open until it is part of a closed run.
pub(crate) fn is_locked(i: &ItemRec) -> bool {
    i.run_id.is_some() && i.run_status.as_deref() != Some("draft")
}

async fn find_item(conn: &mut PgConnection, id: Uuid, lock: bool) -> ApiResult<Option<ItemRec>> {
    if lock {
        // `for update` cannot be combined with the outer join: lock the item row first.
        let locked: Option<Uuid> = sqlx::query_scalar("select id from compensation.item where id = $1 for update")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
        if locked.is_none() {
            return Ok(None);
        }
    }
    let sql = format!("{ITEM_SELECT} where i.id = $1");
    Ok(sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id).fetch_optional(conn).await?.map(|r| item_rec(&r)))
}

pub(crate) async fn item_by_id(conn: &mut PgConnection, id: Uuid) -> ApiResult<Value> {
    let item = find_item(conn, id, false).await?.ok_or_else(ForgaError::not_found)?;
    Ok(item_dto(&item))
}

/// Nest `loadOpen`: the item, `404` when unknown, `409 compensation.itemLocked` in a closed run.
async fn load_open(conn: &mut PgConnection, id: &str) -> ApiResult<ItemRec> {
    let id = parse_id(id)?;
    let item = find_item(conn, id, true).await?.ok_or_else(ForgaError::not_found)?;
    if is_locked(&item) {
        return Err(conflict("compensation.itemLocked", json!({})));
    }
    Ok(item)
}

/// The proven loss of earnings, the amount of an item without rate, or a corrected amount of a manual item.
async fn assign_amount(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    user: &AuthedUser,
    item: &ItemRec,
    amount: f64,
    reason: &str,
) -> ApiResult<()> {
    let rate_missing = item.kind == "compensation" && item.rate.is_none() && !item.correction;
    if item.kind != "loss-of-earnings" && item.source != "manual" && !rate_missing {
        return Err(bad("compensation.amountFixed", json!({})));
    }
    let before = history::load_fields(conn, ITEM, item.id, ITEM_RENAMES, &[]).await?.unwrap_or_default();
    let reason = if reason.is_empty() {
        item.reason.clone()
    } else {
        format!("{reason} ({})", user.display_name)
    };
    sqlx::query("update compensation.item set amount = $2::float8, reason = $3 where id = $1")
        .bind(item.id)
        .bind(amount)
        .bind(&reason)
        .execute(&mut *conn)
        .await?;
    if history::record_updated(conn, actor, ITEM, item.id, None, &before, ITEM_RENAMES).await? {
        history::bump_version(conn, ITEM, item.id).await?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManualBody {
    person_id: String,
    kind: String,
    date: String,
    label: String,
    amount: f64,
    reason: String,
}

async fn create_item(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, MANUAL).await?;
    let body: ManualBody = parse_body(body)?;
    check_uuid("personId", &body.person_id)?;
    one_of("kind", &body.kind, KINDS)?;
    check_date("date", &body.date)?;
    let label = body.label.trim().to_string();
    if label.is_empty() {
        return Err(invalid("label", "Too small: expected string to have >=1 characters"));
    }
    check_money("amount", body.amount, None)?;
    let reason = body.reason.trim().to_string();
    if reason.is_empty() {
        return Err(invalid("reason", "Too small: expected string to have >=1 characters"));
    }
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    if !person_exists(&mut tx, &body.person_id).await? {
        return Err(bad("compensation.unknownPerson", json!({})));
    }
    let department = primary_departments(&mut tx, std::slice::from_ref(&body.person_id))
        .await?
        .remove(&body.person_id);
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into compensation.item
           (id, person_id, department_id, source, source_id, label, kind, date, "from", "to", hours, rate, amount,
            working_hours, correction, reason, run_id, created_at)
           values ($1, $2, $3, 'manual', null, $4, $5, $6, null, null, null, null, $7::float8, false, false, $8, null, now())"#,
    )
    .bind(id)
    .bind(&body.person_id)
    .bind(&department)
    .bind(&label)
    .bind(&body.kind)
    .bind(&body.date)
    .bind(body.amount)
    .bind(format!("{reason} ({})", user.display_name))
    .execute(&mut *tx)
    .await?;
    // Nest does not set `deferredFrom` on a manual item (`undefined`).
    history::record_created_skipping(&mut tx, &actor, ITEM, id, None, ITEM_RENAMES, &["deferredFrom"]).await?;
    let dto = item_by_id(&mut tx, id).await?;
    tx.commit().await?;
    reply(StatusCode::CREATED, dto)
}

#[derive(Deserialize)]
struct AmountBody {
    amount: f64,
    #[serde(default)]
    reason: String,
}

#[derive(Deserialize)]
struct AmountRow {
    id: String,
    amount: f64,
    #[serde(default)]
    reason: String,
}

/// Several amounts at once (list of the loss of earnings in a run); all or none.
async fn set_amounts(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, RUNS).await?;
    let rows: Vec<AmountRow> = parse_body(body)?;
    if rows.is_empty() {
        return Err(invalid("", "Too small: expected array to have >=1 items"));
    }
    for (i, row) in rows.iter().enumerate() {
        check_uuid(&format!("{i}.id"), &row.id)?;
        check_money(&format!("{i}.amount"), row.amount, Some(0.0))?;
    }
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let mut ids = Vec::with_capacity(rows.len());
    for row in &rows {
        let item = load_open(&mut tx, &row.id).await?;
        assign_amount(&mut tx, &actor, &user, &item, row.amount, row.reason.trim()).await?;
        ids.push(item.id);
    }
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        out.push(item_by_id(&mut tx, id).await?);
    }
    tx.commit().await?;
    reply(StatusCode::OK, json!(out))
}

async fn set_amount(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, RUNS).await?;
    let body: AmountBody = parse_body(body)?;
    check_money("amount", body.amount, Some(0.0))?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let item = load_open(&mut tx, &id).await?;
    assign_amount(&mut tx, &actor, &user, &item, body.amount, body.reason.trim()).await?;
    let dto = item_by_id(&mut tx, item.id).await?;
    tx.commit().await?;
    reply(StatusCode::OK, dto)
}

/// Deletes a manual item that is not in a closed run. Nest has no decorator here: the service checks the permission.
async fn remove_item(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    if !AuthState::can(&user, MANUAL) {
        return Err(forbidden(MANUAL));
    }
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let item = load_open(&mut tx, &id).await?;
    if item.source != "manual" {
        return Err(bad("compensation.notManual", json!({})));
    }
    history::record_deleted(&mut tx, &actor, ITEM, item.id, None).await?;
    sqlx::query("delete from compensation.item where id = $1")
        .bind(item.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ----- apply (Nest `ItemsService.apply`) -----

/// An item as a source wants it to be; amounts already paid out are corrected by the difference.
#[derive(Debug, Clone)]
pub(crate) struct Desired {
    pub person_id: String,
    pub department_id: Option<String>,
    pub kind: String,
    pub label: String,
    pub date: String,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub hours: Option<f64>,
    pub rate: Option<f64>,
    pub amount: Option<f64>,
    pub working_hours: bool,
}

/// Values written to an open item (`Desired` plus the correction flag and the reason).
struct Values {
    person_id: String,
    department_id: Option<String>,
    kind: String,
    label: String,
    date: String,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    hours: Option<f64>,
    rate: Option<f64>,
    amount: Option<f64>,
    working_hours: bool,
    correction: bool,
    reason: String,
}

impl Values {
    fn of(row: &Desired, amount: Option<f64>, correction: bool, reason: String) -> Self {
        Self {
            person_id: row.person_id.clone(),
            department_id: row.department_id.clone(),
            kind: row.kind.clone(),
            label: row.label.clone(),
            date: row.date.clone(),
            from: row.from,
            to: row.to,
            hours: row.hours,
            rate: row.rate,
            amount,
            working_hours: row.working_hours,
            correction,
            reason,
        }
    }
}

fn key_of(person_id: &str, kind: &str) -> String {
    format!("{person_id}|{kind}")
}

async fn remove_record(conn: &mut PgConnection, actor: &HistoryActor, id: Uuid) -> ApiResult<()> {
    history::record_deleted(conn, actor, ITEM, id, None).await?;
    sqlx::query("delete from compensation.item where id = $1")
        .bind(id)
        .execute(conn)
        .await?;
    Ok(())
}

/// One open item per key with these values: the existing one (preferably the one in a run or deferred), else a new one.
async fn keep(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    open: &mut BTreeMap<String, Vec<ItemRec>>,
    source: &str,
    source_id: &str,
    k: &str,
    v: &Values,
) -> ApiResult<()> {
    let mut list = open.remove(k).unwrap_or_default();
    // Stable: items in a run or deferred first.
    list.sort_by_key(|i| std::cmp::Reverse(i.run_id.is_some() || i.deferred_from.is_some()));
    for extra in list.iter().skip(1) {
        remove_record(conn, actor, extra.id).await?;
    }
    match list.first() {
        Some(existing) => {
            let before = history::load_fields(conn, ITEM, existing.id, ITEM_RENAMES, &[])
                .await?
                .unwrap_or_default();
            sqlx::query(
                r#"update compensation.item set person_id = $2, department_id = $3, kind = $4, label = $5, date = $6,
                       "from" = $7, "to" = $8, hours = $9, rate = $10::float8, amount = $11::float8,
                       working_hours = $12, correction = $13, reason = $14
                   where id = $1"#,
            )
            .bind(existing.id)
            .bind(&v.person_id)
            .bind(&v.department_id)
            .bind(&v.kind)
            .bind(&v.label)
            .bind(&v.date)
            .bind(v.from)
            .bind(v.to)
            .bind(v.hours)
            .bind(v.rate)
            .bind(v.amount)
            .bind(v.working_hours)
            .bind(v.correction)
            .bind(&v.reason)
            .execute(&mut *conn)
            .await?;
            if history::record_updated(conn, actor, ITEM, existing.id, None, &before, ITEM_RENAMES).await? {
                history::bump_version(conn, ITEM, existing.id).await?;
            }
        }
        None => {
            let id = Uuid::now_v7();
            sqlx::query(
                r#"insert into compensation.item
                   (id, person_id, department_id, source, source_id, label, kind, date, "from", "to", hours, rate,
                    amount, working_hours, correction, reason, run_id, deferred_from, created_at)
                   values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12::float8, $13::float8, $14, $15, $16,
                           null, null, now())"#,
            )
            .bind(id)
            .bind(&v.person_id)
            .bind(&v.department_id)
            .bind(source)
            .bind(source_id)
            .bind(&v.label)
            .bind(&v.kind)
            .bind(&v.date)
            .bind(v.from)
            .bind(v.to)
            .bind(v.hours)
            .bind(v.rate)
            .bind(v.amount)
            .bind(v.working_hours)
            .bind(v.correction)
            .bind(&v.reason)
            .execute(&mut *conn)
            .await?;
            history::record_created(conn, actor, ITEM, id, None, ITEM_RENAMES).await?;
        }
    }
    Ok(())
}

/// Brings the items of a source (a report, a session, an allowance) to the desired state: open items are updated in
/// place (so they keep their draft run, "deferred" mark and amounts entered by hand), open items no longer wanted are
/// removed, and for amounts already in a closed run a correction item with the difference is added.
pub(crate) async fn apply_items(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    source: &str,
    source_id: &str,
    desired: &[Desired],
) -> ApiResult<()> {
    let sql = format!("{ITEM_SELECT} where i.source = $1 and i.source_id = $2 order by i.created_at, i.id");
    let existing: Vec<ItemRec> = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(source)
        .bind(source_id)
        .fetch_all(&mut *conn)
        .await?
        .iter()
        .map(item_rec)
        .collect();
    let mut locked: BTreeMap<String, f64> = BTreeMap::new();
    let mut open: BTreeMap<String, Vec<ItemRec>> = BTreeMap::new();
    for item in &existing {
        let k = key_of(&item.person_id, &item.kind);
        if is_locked(item) {
            let sum = locked.get(&k).copied().unwrap_or(0.0) + item.amount.unwrap_or(0.0);
            locked.insert(k, round2(sum));
        } else {
            open.entry(k).or_default().push(item.clone());
        }
    }
    let mut wanted: HashSet<String> = HashSet::new();
    for row in desired {
        let k = key_of(&row.person_id, &row.kind);
        wanted.insert(k.clone());
        // An amount entered by hand stays while the source still has none (loss of earnings, no rate).
        let current = open
            .get(&k)
            .and_then(|list| list.iter().find(|i| !i.correction))
            .cloned();
        let entered = match (&row.amount, &current) {
            (None, Some(c)) => c.amount,
            _ => None,
        };
        let amount = row.amount.or(entered);
        match locked.get(&k).copied() {
            None => {
                let reason = match (&entered, &current) {
                    (Some(_), Some(c)) => c.reason.clone(),
                    _ => String::new(),
                };
                keep(conn, actor, &mut open, source, source_id, &k, &Values::of(row, amount, false, reason)).await?;
            }
            Some(paid) if amount.is_some_and(|a| round2(a - paid) != 0.0) => {
                let mut values = Values::of(row, Some(round2(amount.unwrap_or(0.0) - paid)), true, String::new());
                values.hours = None;
                values.rate = None;
                keep(conn, actor, &mut open, source, source_id, &k, &values).await?;
            }
            Some(_) => {
                for item in open.remove(&k).unwrap_or_default() {
                    remove_record(conn, actor, item.id).await?;
                }
            }
        }
    }
    // A person removed from the source after payout: reverse the amount.
    for (k, paid) in &locked {
        if wanted.contains(k) || *paid == 0.0 {
            continue;
        }
        let Some(sample) = existing.iter().find(|i| &key_of(&i.person_id, &i.kind) == k) else {
            continue;
        };
        let values = Values {
            person_id: sample.person_id.clone(),
            department_id: sample.department_id.clone(),
            kind: sample.kind.clone(),
            label: sample.label.clone(),
            date: sample.date.clone(),
            from: sample.from,
            to: sample.to,
            hours: None,
            rate: None,
            amount: Some(-paid),
            working_hours: false,
            correction: true,
            reason: String::new(),
        };
        keep(conn, actor, &mut open, source, source_id, k, &values).await?;
    }
    for list in std::mem::take(&mut open).into_values() {
        for item in list {
            remove_record(conn, actor, item.id).await?;
        }
    }
    Ok(())
}

// ----- function holders -----

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HolderBody {
    person_id: String,
    function_key: String,
    from: String,
    to: Option<String>,
}

async fn holder_dto(conn: &mut PgConnection, id: Uuid) -> ApiResult<Value> {
    let r = sqlx::query(
        r#"select id, person_id, function_key, "from", "to", version from compensation.function_holder where id = $1"#,
    )
    .bind(id)
    .fetch_optional(conn)
    .await?
    .ok_or_else(ForgaError::not_found)?;
    Ok(json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "personId": r.get::<String, _>("person_id"),
        "functionKey": r.get::<String, _>("function_key"),
        "from": r.get::<String, _>("from"),
        "to": r.get::<Option<String>, _>("to"),
        "source": "module",
        "version": r.get::<i32, _>("version"),
    }))
}

/// Body check and Nest `FunctionsService.validate`.
async fn validate_holder(conn: &mut PgConnection, body: &HolderBody) -> ApiResult<()> {
    check_uuid("personId", &body.person_id)?;
    if body.function_key.is_empty() {
        return Err(invalid("functionKey", "Too small: expected string to have >=1 characters"));
    }
    check_date("from", &body.from)?;
    if let Some(to) = &body.to {
        check_date("to", to)?;
    }
    let config = load_config(conn).await?;
    let allowance = config
        .function_allowances
        .iter()
        .find(|f| f.key == body.function_key)
        .ok_or_else(|| bad("compensation.unknownFunction", json!({ "key": body.function_key })))?;
    if allowance.office.is_some() {
        return Err(bad("compensation.functionFromOffices", json!({ "key": body.function_key })));
    }
    if body.to.as_deref().is_some_and(|to| to < body.from.as_str()) {
        return Err(bad("compensation.endBeforeStart", json!({})));
    }
    if !person_exists(conn, &body.person_id).await? {
        return Err(bad("compensation.unknownPerson", json!({})));
    }
    Ok(())
}

async fn create_holder(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, RUNS).await?;
    let body: HolderBody = parse_body(body)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    validate_holder(&mut tx, &body).await?;
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into compensation.function_holder (id, person_id, function_key, "from", "to")
           values ($1, $2, $3, $4, $5)"#,
    )
    .bind(id)
    .bind(&body.person_id)
    .bind(&body.function_key)
    .bind(&body.from)
    .bind(&body.to)
    .execute(&mut *tx)
    .await?;
    history::record_created(&mut tx, &actor, HOLDER, id, None, &[]).await?;
    let dto = holder_dto(&mut tx, id).await?;
    tx.commit().await?;
    reply(StatusCode::CREATED, dto)
}

async fn update_holder(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, RUNS).await?;
    let body: HolderBody = parse_body(body)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    validate_holder(&mut tx, &body).await?;
    let id = parse_id(&id)?;
    let locked: Option<Uuid> = sqlx::query_scalar("select id from compensation.function_holder where id = $1 for update")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    if locked.is_none() {
        return Err(ForgaError::not_found());
    }
    let before = history::load_fields(&mut tx, HOLDER, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update compensation.function_holder
           set person_id = $2, function_key = $3, "from" = $4, "to" = $5 where id = $1"#,
    )
    .bind(id)
    .bind(&body.person_id)
    .bind(&body.function_key)
    .bind(&body.from)
    .bind(&body.to)
    .execute(&mut *tx)
    .await?;
    if history::record_updated(&mut tx, &actor, HOLDER, id, None, &before, &[]).await? {
        history::bump_version(&mut tx, HOLDER, id).await?;
    }
    let dto = holder_dto(&mut tx, id).await?;
    tx.commit().await?;
    reply(StatusCode::OK, dto)
}

async fn remove_holder(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = authorize(&auth, &jar, &headers, RUNS).await?;
    let id = parse_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let result = sqlx::query("delete from compensation.function_holder where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() == 0 {
        return Err(ForgaError::not_found());
    }
    history::record_deleted(&mut tx, &actor, HOLDER, id, None).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ----- generating the allowances of a year -----

/// First and last month (1–12) a holding covers in the year; `None` when it does not touch the year.
fn held_span(year: i32, from: &str, to: Option<&str>) -> Option<(i64, i64)> {
    let start = format!("{year}-01-01");
    let end = format!("{year}-12-31");
    if from > end.as_str() || to.is_some_and(|t| t < start.as_str()) {
        return None;
    }
    let month = |date: &str| date.get(5..7).and_then(|m| m.parse::<i64>().ok()).unwrap_or(1);
    let first = if from < start.as_str() { 1 } else { month(from) };
    let last = match to {
        Some(t) if t <= end.as_str() => month(t),
        _ => 12,
    };
    Some((first, last))
}

/// Share of an annual allowance for a holder in a year: by full and started months held, or the full amount for the
/// holder on 31 December (Nest `allowanceShare`).
pub(crate) fn allowance_share(amount: f64, year: i32, from: &str, to: Option<&str>, split: &str) -> f64 {
    let Some((first, last)) = held_span(year, from, to) else {
        return 0.0;
    };
    if split == "holder-at-year-end" {
        let end = format!("{year}-12-31");
        return if to.is_none_or(|t| t >= end.as_str()) { amount } else { 0.0 };
    }
    round2(amount * (last - first + 1) as f64 / 12.0)
}

struct Holder {
    /// The ID of the holder kept in this module (none for holders from the offices of the person files).
    id: Option<Uuid>,
    person_id: String,
    function_key: String,
    from: String,
    to: Option<String>,
}

/// Holders kept here for functions without an office, and the office holders of the person files for the others.
async fn all_holders(pool: &PgPool, conn: &mut PgConnection, config: &Config) -> ApiResult<Vec<Holder>> {
    let linked: HashSet<&str> = config
        .function_allowances
        .iter()
        .filter(|f| f.office.is_some())
        .map(|f| f.key.as_str())
        .collect();
    let stored = sqlx::query(
        r#"select id, person_id, function_key, "from", "to" from compensation.function_holder
           order by function_key asc, "from" asc"#,
    )
    .fetch_all(&mut *conn)
    .await?;
    let person_ids: Vec<String> = stored
        .iter()
        .map(|r| r.get::<String, _>("person_id"))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let restricted = restricted_ids(pool, &person_ids).await?;
    let mut out: Vec<Holder> = stored
        .iter()
        .map(|r| Holder {
            id: Some(r.get("id")),
            person_id: r.get("person_id"),
            function_key: r.get("function_key"),
            from: r.get("from"),
            to: r.get("to"),
        })
        .filter(|h| !linked.contains(h.function_key.as_str()) && !restricted.contains(&h.person_id))
        .collect();
    let offices: Vec<String> = config
        .function_allowances
        .iter()
        .filter_map(|f| f.office.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if !offices.is_empty() {
        let not_restricted =
            forga_core::privacy::not_restricted_sql(pool, "o.person_id::text").await;
        let holdings_sql = format!(
            r#"select o.person_id::text as person_id, o.office, o.department_id, o."from"::text as "from",
                      o."to"::text as "to"
               from masterdata.office_assignment o
               where o.office = any($1)
                 {not_restricted}"#
        );
        let holdings = sqlx::query(sqlx::AssertSqlSafe(holdings_sql.as_str()))
            .bind(&offices)
            .fetch_all(&mut *conn)
            .await?;
        for f in &config.function_allowances {
            let Some(office) = &f.office else { continue };
            for h in &holdings {
                if &h.get::<String, _>("office") != office {
                    continue;
                }
                let department: Option<String> = h.get("department_id");
                if !f.department_ids.is_empty()
                    && !department.as_ref().is_some_and(|d| f.department_ids.contains(d))
                {
                    continue;
                }
                out.push(Holder {
                    id: None,
                    person_id: h.get("person_id"),
                    function_key: f.key.clone(),
                    from: h.get("from"),
                    to: h.get("to"),
                });
            }
        }
    }
    out.sort_by(|a, b| a.function_key.cmp(&b.function_key).then(a.from.cmp(&b.from)));
    Ok(out)
}

/// One person's allowance of a function in a year: what the generation pays and the preview shows.
struct PlannedAllowance {
    function_key: String,
    person_id: String,
    /// Holding period clipped to the year.
    from: String,
    to: String,
    /// Full and started months held in the year (at most 12).
    months: i64,
    amount: f64,
    holder_ids: Vec<Uuid>,
    from_offices: bool,
}

/// The allowances of a year per function (in the order of the settings) and person (in the order of their first
/// holding) from the holders overlapping the year. The single place the amounts come from.
fn plan_allowances(holders: &[Holder], config: &Config, year: i32) -> Vec<PlannedAllowance> {
    let year_start = format!("{year}-01-01");
    let year_end = format!("{year}-12-31");
    let mut out = Vec::new();
    for allowance in &config.function_allowances {
        let mut planned: Vec<PlannedAllowance> = Vec::new();
        for h in holders.iter().filter(|h| h.function_key == allowance.key) {
            let Some((first, last)) = held_span(year, &h.from, h.to.as_deref()) else {
                continue;
            };
            let share = allowance_share(allowance.amount, year, &h.from, h.to.as_deref(), &config.function_split);
            let from = if h.from < year_start { year_start.clone() } else { h.from.clone() };
            let to = h.to.clone().filter(|t| *t < year_end).unwrap_or_else(|| year_end.clone());
            match planned.iter_mut().find(|p| p.person_id == h.person_id) {
                Some(p) => {
                    p.amount += share;
                    p.months = (p.months + last - first + 1).min(12);
                    p.from = p.from.clone().min(from);
                    p.to = p.to.clone().max(to);
                    p.holder_ids.extend(h.id);
                    p.from_offices |= h.id.is_none();
                }
                None => planned.push(PlannedAllowance {
                    function_key: allowance.key.clone(),
                    person_id: h.person_id.clone(),
                    from,
                    to,
                    months: last - first + 1,
                    amount: share,
                    holder_ids: h.id.into_iter().collect(),
                    from_offices: h.id.is_none(),
                }),
            }
        }
        for p in &mut planned {
            p.amount = round2(p.amount).min(allowance.amount);
        }
        out.extend(planned);
    }
    out
}

#[derive(Deserialize)]
struct YearQuery {
    year: Option<i32>,
}

/// `GET /api/compensation/functions/year?year` (`compensation.runs`): the holders of the year with their holding period
/// in the year, months, the allowance the generation pays, and whether items were generated (their sum, and paid out
/// already). Several holdings of one person and function are merged into one row listing all `holderIds`.
async fn year_rows(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Query(q): Query<YearQuery>) -> Reply {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, RUNS).await?;
    let year = q.year.unwrap_or_else(|| berlin_today()[..4].parse().unwrap_or(2026));
    if !(2000..=2100).contains(&year) {
        return Err(invalid("year", "Expected a whole number between 2000 and 2100"));
    }
    let mut conn = auth.db.pool.acquire().await?;
    let config = load_config(&mut conn).await?;
    let year_start = format!("{year}-01-01");
    let year_end = format!("{year}-12-31");
    let holders: Vec<Holder> = all_holders(&auth.db.pool, &mut conn, &config)
        .await?
        .into_iter()
        .filter(|h| h.from <= year_end && h.to.as_deref().is_none_or(|t| t >= year_start.as_str()))
        .collect();
    let plan = plan_allowances(&holders, &config, year);
    let person_ids: Vec<Uuid> = plan.iter().filter_map(|p| Uuid::parse_str(&p.person_id).ok()).collect();
    let names: HashMap<String, (String, String)> = sqlx::query(
        "select id::text as id, last_name, first_name from masterdata.person where id = any($1)",
    )
    .bind(&person_ids)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|r| (r.get("id"), (r.get("last_name"), r.get("first_name"))))
    .collect();
    let items = sqlx::query(
        r#"select i.source_id, i.person_id, bool_or(i.run_id is not null and r.status <> 'draft') as locked,
                  coalesce(sum(i.amount), 0)::float8 as amount
           from compensation.item i left join compensation.run r on r.id = i.run_id
           where i.source = 'function' and i.source_id like $1
           group by i.source_id, i.person_id"#,
    )
    .bind(format!("{year}:%"))
    .fetch_all(&mut *conn)
    .await?;
    let generated: HashMap<(String, String), (bool, f64)> = items
        .iter()
        .map(|r| {
            let source_id: String = r.get("source_id");
            let key = source_id.split_once(':').map(|(_, k)| k.to_string()).unwrap_or_default();
            ((key, r.get("person_id")), (r.get::<bool, _>("locked"), round2(r.get::<f64, _>("amount"))))
        })
        .collect();
    let mut rows: Vec<(usize, String, Value)> = plan
        .iter()
        .map(|p| {
            let order = config.function_allowances.iter().position(|f| f.key == p.function_key).unwrap_or(usize::MAX);
            let name = names.get(&p.person_id).map(|(l, f)| format!("{l}, {f}")).unwrap_or_else(|| "–".into());
            let state = generated.get(&(p.function_key.clone(), p.person_id.clone()));
            let value = json!({
                "functionKey": p.function_key,
                "personId": p.person_id,
                "personName": name,
                "from": p.from,
                "to": p.to,
                "months": p.months,
                "amount": p.amount,
                "generated": state.is_some(),
                "generatedAmount": state.map(|s| s.1),
                "paid": state.is_some_and(|s| s.0),
                "source": if p.from_offices { "masterdata" } else { "module" },
                "holderIds": p.holder_ids.iter().map(Uuid::to_string).collect::<Vec<_>>(),
            });
            (order, name.to_lowercase(), value)
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok((StatusCode::OK, Json(Value::Array(rows.into_iter().map(|r| r.2).collect()))))
}

#[derive(Deserialize)]
struct GenerateBody {
    year: i64,
}

/// Items for the allowances of a year (dated 31 December). Running it again replaces open items; amounts already paid
/// out are corrected. Returns the functions with more holders than allowed.
async fn generate(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, RUNS).await?;
    let body: GenerateBody = parse_body(body)?;
    if !(2000..=2100).contains(&body.year) {
        return Err(invalid("year", "Expected a whole number between 2000 and 2100"));
    }
    let year = body.year as i32;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let config = load_config(&mut tx).await?;
    let year_start = format!("{year}-01-01");
    let year_end = format!("{year}-12-31");
    let holders: Vec<Holder> = all_holders(&auth.db.pool, &mut tx, &config)
        .await?
        .into_iter()
        .filter(|h| h.from <= year_end && h.to.as_deref().is_none_or(|t| t >= year_start.as_str()))
        .collect();
    let person_ids: Vec<String> = holders
        .iter()
        .map(|h| h.person_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let departments = primary_departments(&mut tx, &person_ids).await?;
    let plan = plan_allowances(&holders, &config, year);
    let mut count = 0;
    let mut exceeded = Vec::new();
    for allowance in &config.function_allowances {
        let name_de = allowance.name.get("de").and_then(Value::as_str).unwrap_or("");
        let rows: Vec<Desired> = plan
            .iter()
            .filter(|p| p.function_key == allowance.key && p.amount > 0.0)
            .map(|p| Desired {
                department_id: departments.get(&p.person_id).cloned(),
                person_id: p.person_id.clone(),
                kind: "flat-rate".into(),
                label: format!("{name_de} {year}"),
                date: year_end.clone(),
                from: None,
                to: None,
                hours: None,
                rate: None,
                amount: Some(p.amount),
                working_hours: false,
            })
            .collect();
        apply_items(&mut tx, &actor, "function", &format!("{year}:{}", allowance.key), &rows).await?;
        count += rows.len();
        // Holders at the same time: the maximum over the days where holders change.
        let own: Vec<&Holder> = holders.iter().filter(|h| h.function_key == allowance.key).collect();
        let days: HashSet<&str> = own
            .iter()
            .map(|h| if h.from < year_start { year_start.as_str() } else { h.from.as_str() })
            .collect();
        let peak = days
            .iter()
            .map(|d| {
                own.iter()
                    .filter(|h| h.from.as_str() <= *d && h.to.as_deref().is_none_or(|t| t >= *d))
                    .count()
            })
            .max()
            .unwrap_or(0);
        if let Some(max) = allowance.max_holders {
            if peak as i64 > max {
                exceeded.push(json!({ "functionKey": allowance.key, "holders": peak, "maxHolders": max }));
            }
        }
    }
    tx.commit().await?;
    reply(StatusCode::OK, json!({ "items": count, "exceeded": exceeded }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoveGeneratedBody {
    year: i64,
    function_key: Option<String>,
    person_id: Option<String>,
}

/// An item of a generated allowance may be removed unless it is part of a closed run.
pub(crate) fn removable(run_id: Option<Uuid>, run_status: Option<&str>) -> bool {
    run_id.is_none() || run_status == Some("draft")
}

/// Removes the generated allowance items of a year (optionally of one function and person) that are not settled yet: items without a
/// run or in a draft run. Items in a closed run stay (`kept`); manual items and other sources are never touched.
/// Run totals are computed from the items, so a draft run is current right after.
async fn remove_generated(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, RUNS).await?;
    let body: RemoveGeneratedBody = parse_body(body)?;
    if !(2000..=2100).contains(&body.year) {
        return Err(invalid("year", "Expected a whole number between 2000 and 2100"));
    }
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let pattern = match &body.function_key {
        Some(key) => format!("{}:{}", body.year, key),
        None => format!("{}:%", body.year),
    };
    // `like` also matches a function key with wildcard characters: compare exactly when one function is meant.
    let rows = sqlx::query(
        r#"select i.id, i.run_id, r.status as run_status
           from compensation.item i left join compensation.run r on r.id = i.run_id
           where i.source = 'function' and (case when $2 then i.source_id = $1 else i.source_id like $1 end)
             and ($3::text is null or i.person_id = $3)
           order by i.id for update of i"#,
    )
    .bind(&pattern)
    .bind(body.function_key.is_some())
    .bind(&body.person_id)
    .fetch_all(&mut *tx)
    .await?;
    let (mut removed, mut kept) = (0, 0);
    for row in &rows {
        let status: Option<String> = row.get("run_status");
        if removable(row.get("run_id"), status.as_deref()) {
            remove_record(&mut tx, &actor, row.get("id")).await?;
            removed += 1;
        } else {
            kept += 1;
        }
    }
    tx.commit().await?;
    audit(
        &auth.db.pool,
        &user,
        "compensation.functions-removed",
        json!({ "year": body.year, "functionKey": body.function_key, "removedFor": body.person_id.is_some(), "removed": removed, "kept": kept }),
    )
    .await?;
    reply(StatusCode::OK, json!({ "removed": removed, "kept": kept }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unsettled_items_are_removable() {
        let run = Some(Uuid::nil());
        assert!(removable(None, None));
        assert!(removable(run, Some("draft")));
        assert!(!removable(run, Some("closed")));
        assert!(!removable(run, Some("paid")));
    }

    #[test]
    fn allowance_share_by_months() {
        assert_eq!(allowance_share(1200.0, 2026, "2022-01-01", None, "by-months"), 1200.0);
        assert_eq!(allowance_share(1200.0, 2026, "2026-07-15", None, "by-months"), 600.0);
        assert_eq!(allowance_share(1200.0, 2026, "2020-01-01", Some("2026-03-31"), "by-months"), 300.0);
        assert_eq!(allowance_share(1200.0, 2026, "2027-01-01", None, "by-months"), 0.0);
        assert_eq!(allowance_share(1200.0, 2026, "2020-01-01", Some("2025-12-31"), "by-months"), 0.0);
    }

    #[test]
    fn allowance_share_holder_at_year_end() {
        assert_eq!(allowance_share(500.0, 2026, "2026-05-01", None, "holder-at-year-end"), 500.0);
        assert_eq!(allowance_share(500.0, 2026, "2026-05-01", Some("2026-10-01"), "holder-at-year-end"), 0.0);
    }

    #[test]
    fn plan_clips_holdings_to_the_year_and_sums_per_person() {
        let config = Config {
            function_allowances: vec![Allowance { key: "leader".into(), amount: 1200.0, ..Allowance::default() }],
            ..Config::default()
        };
        let holder = |person: &str, from: &str, to: Option<&str>| Holder {
            id: Some(Uuid::nil()),
            person_id: person.into(),
            function_key: "leader".into(),
            from: from.into(),
            to: to.map(String::from),
        };
        let holders = [
            holder("a", "2020-01-01", Some("2026-03-31")),
            holder("b", "2026-04-01", None),
            holder("c", "2020-01-01", Some("2025-12-31")),
        ];
        let plan = plan_allowances(&holders, &config, 2026);
        assert_eq!(plan.len(), 2);
        assert_eq!((plan[0].person_id.as_str(), plan[0].from.as_str(), plan[0].to.as_str(), plan[0].months, plan[0].amount), ("a", "2026-01-01", "2026-03-31", 3, 300.0));
        assert_eq!((plan[1].person_id.as_str(), plan[1].from.as_str(), plan[1].to.as_str(), plan[1].months, plan[1].amount), ("b", "2026-04-01", "2026-12-31", 9, 900.0));
    }

    #[test]
    fn plan_merges_holdings_and_handles_the_last_day() {
        let config = Config {
            function_allowances: vec![Allowance { key: "leader".into(), amount: 1200.0, ..Allowance::default() }],
            ..Config::default()
        };
        let holder = |from: &str, to: Option<&str>| Holder {
            id: Some(Uuid::from_u128(1)),
            person_id: "a".into(),
            function_key: "leader".into(),
            from: from.into(),
            to: to.map(String::from),
        };
        let merged = plan_allowances(&[holder("2026-01-01", Some("2026-02-28")), holder("2026-02-01", Some("2026-05-31"))], &config, 2026);
        assert_eq!(merged.len(), 1);
        assert_eq!((merged[0].months, merged[0].amount, merged[0].holder_ids.len()), (6, 600.0, 2));
        assert_eq!((merged[0].from.as_str(), merged[0].to.as_str()), ("2026-01-01", "2026-05-31"));
        let last_day = plan_allowances(&[holder("2026-12-31", None)], &config, 2026);
        assert_eq!((last_day[0].months, last_day[0].amount), (1, 100.0));
        assert!(plan_allowances(&[holder("2027-01-01", None)], &config, 2026).is_empty());
    }

    #[test]
    fn money_must_be_cents() {
        assert!(check_money("amount", 12.34, None).is_ok());
        assert!(check_money("amount", 12.345, None).is_err());
        assert!(check_money("amount", -1.0, Some(0.0)).is_err());
    }
}
