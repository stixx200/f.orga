//! Cost-recovery write routes (Nest `NoticesController` / `NoticesService`): notice steps from draft to payment,
//! payments and refunds, the address book of debtors and the legal ground chosen on an incident.
//!
//! Every change runs in one transaction and writes `core.history` entries for the historized entities (notice, address
//! book entry, chosen offense) with `forga_core::history`. The audit entries of the notice steps are written like Nest
//! `Audit.log`, independent of the transaction.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Duration, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::events::{self, names, EventContext};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor, HistoryEntry};
use forga_core::incident_assessment;
use forga_core::validate::{berlin_today, check_date, invalid, parse_body, text};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use super::calculation::{is_active_payment, paid_of, round2, total_of};
use super::incident_calc::{
    build_debtors, calculate, fill_template, load_incident, position_key, suggest_offense,
};
use super::letters;
use super::settings;
use super::{is_overdue, refund_due, to_notice_dto, NOTICE_COLUMNS};

pub(crate) const READ: &str = "cost-recovery.read";
pub(crate) const WRITE: &str = "cost-recovery.write";
const ISSUE: &str = "cost-recovery.issue";
const REFUND: &str = "cost-recovery.refund";
const ENDED: &[&str] = &["cancelled", "amended", "discarded"];

const NOTICE: &str = "cost_recovery.notice";
const ADDRESS_BOOK: &str = "cost_recovery.address_book";
const INCIDENT_OFFENSE: &str = "cost_recovery.incident_offense";

/// `OPEN_STATUSES`, `IN_EFFECT_STATUSES` of the contracts.
const OPEN: &[&str] = &["issued", "handed-over", "objection"];
pub(crate) const IN_EFFECT: &[&str] = &["issued", "handed-over", "objection", "paid"];
const IN_EFFECT_OR_CANCELLED: &[&str] = &["issued", "handed-over", "objection", "paid", "cancelled"];

/// Fields Nest never sets when it creates an amendment (`undefined`): they stay out of its `created` history.
const AMENDMENT_CREATE_SKIP: &[&str] = &[
    "submittedAt",
    "submittedBy",
    "submittedById",
    "lastEditedBy",
    "lastEditedById",
    "issuedAt",
    "issuedBy",
    "dueOn",
    "handedOverAt",
    "changeReportedAt",
    "pdf",
    "objection",
    "cancellation",
    "paidOn",
    "payments",
    "reminders",
    "amendedById",
    "amendedByNumber",
];

/// Draft create additionally omits amendment links Nest left unset on `em.create(NoticeEntity, …)`.
const NOTICE_CREATE_SKIP: &[&str] = &[
    "submittedAt",
    "submittedBy",
    "submittedById",
    "lastEditedBy",
    "lastEditedById",
    "issuedAt",
    "issuedBy",
    "dueOn",
    "handedOverAt",
    "changeReportedAt",
    "pdf",
    "objection",
    "cancellation",
    "paidOn",
    "payments",
    "reminders",
    "amendedById",
    "amendedByNumber",
    "amendsId",
    "amendsNumber",
];

/// Nest `pdf` is a lazy blob; storing its bytes in history is useless noise (and huge). Skip on every notice update.
const NOTICE_HISTORY_SKIP: &[&str] = &["pdf"];

const POSITION_KINDS: &[&str] = &[
    "personnel",
    "vehicle",
    "material",
    "third-party",
    "other-brigade",
    "flat-rate",
    "other",
];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/cost-recovery/notices", post(create_notice))
        .route("/api/cost-recovery/notices/{id}", put(update_notice).delete(remove_notice))
        .route("/api/cost-recovery/notices/{id}/recalculate", post(recalculate))
        .route("/api/cost-recovery/notices/{id}/submit", post(submit))
        .route("/api/cost-recovery/notices/{id}/return", post(return_to_draft))
        .route("/api/cost-recovery/notices/{id}/issue", post(issue))
        .route("/api/cost-recovery/notices/{id}/hand-over", post(hand_over))
        .route("/api/cost-recovery/notices/{id}/amend", post(amend))
        .route("/api/cost-recovery/notices/{id}/payments", post(add_payment))
        .route("/api/cost-recovery/notices/{id}/refunds", post(refund))
        .route(
            "/api/cost-recovery/notices/{id}/payments/{payment_id}/reverse",
            post(reverse_payment),
        )
        .route("/api/cost-recovery/notices/{id}/reminders", post(remind))
        .route("/api/cost-recovery/notices/{id}/objection", post(objection))
        .route("/api/cost-recovery/notices/{id}/discard", post(discard))
        .route("/api/cost-recovery/notices/{id}/cancel", post(cancel))
        .route("/api/cost-recovery/incidents/{incident_id}/assessment", put(set_assessment))
        .route("/api/cost-recovery/debtors", post(create_debtor))
        .route("/api/cost-recovery/debtors/{id}", put(update_debtor).delete(remove_debtor))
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

fn bad(code: &str, params: Value) -> ForgaError {
    ForgaError::bad_request(code).with_params(params)
}

fn conflict(code: &str, params: Value) -> ForgaError {
    ForgaError::conflict(code).with_params(params)
}

fn not_found() -> ForgaError {
    ForgaError::not_found()
}

fn not_found_with(code: &str) -> ForgaError {
    ForgaError::new(StatusCode::NOT_FOUND, code)
}

/// CSRF, session and the permission held anywhere (Nest `@RequirePermissions`).
async fn authorize(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap, permission: &str) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    require_permission(auth, &user, permission).await?;
    Ok(user)
}

fn notice_id(id: &str) -> ApiResult<Uuid> {
    Uuid::parse_str(id).map_err(|_| not_found())
}

fn berlin_date(at: DateTime<Utc>) -> String {
    at.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

/// A number as JS `JSON.stringify` writes it: whole numbers without a fraction.
fn num(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// The value with all numbers in the form of `num`, to compare contents like JS does.
fn canonical(value: &Value) -> Value {
    match value {
        Value::Number(n) => n.as_f64().map(num).unwrap_or_else(|| value.clone()),
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), canonical(v))).collect::<Map<_, _>>()),
        other => other.clone(),
    }
}

/// `money`: a multiple of 0.01.
fn check_money(path: &str, value: f64) -> ApiResult<()> {
    let cents = value * 100.0;
    if (cents - cents.round()).abs() < 1e-6 {
        Ok(())
    } else {
        Err(invalid(path, "Invalid number: must be a multiple of 0.01"))
    }
}

/// Display name without a role in brackets, e.g. "Erika Muster (Verwaltung / Kasse)" (Nest `withoutRole`).
fn without_role(name: &str) -> String {
    let trimmed = name.trim_end();
    if trimmed.ends_with(')') {
        if let Some(open) = trimmed.rfind('(') {
            if !trimmed[open + 1..trimmed.len() - 1].contains(')') {
                return trimmed[..open].trim_end().to_string();
            }
        }
    }
    name.to_string()
}

/// Nest `Audit.log`: writes immediately, independent of the caller's transaction.
pub(crate) async fn audit(pool: &PgPool, user: &AuthedUser, action: &str, details: Value) -> ApiResult<()> {
    forga_core::auth::audit_for(pool, user, action, details).await
}

/// Audit entry of a step of the notice (Nest `logged`): `{ noticeId, number, status, ...details }`.
async fn logged(pool: &PgPool, user: &AuthedUser, action: &str, dto: &Value, details: Value) -> ApiResult<()> {
    let mut entry = json!({
        "noticeId": dto["id"],
        "number": dto["number"],
        "status": dto["status"],
    });
    if let (Some(target), Some(extra)) = (entry.as_object_mut(), details.as_object()) {
        for (key, value) in extra {
            target.insert(key.clone(), value.clone());
        }
    }
    audit(pool, user, &format!("cost-recovery.{action}"), canonical(&entry)).await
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

/// Notice updates: skip the lazy `pdf` blob in history (Nest payload would otherwise dump binary).
async fn finish_notice_update(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    id: Uuid,
    before: &history::Fields,
) -> ApiResult<()> {
    if history::record_updated_skipping(conn, actor, NOTICE, id, None, before, &[], NOTICE_HISTORY_SKIP)
        .await?
    {
        history::bump_version(conn, NOTICE, id).await?;
    }
    Ok(())
}

// ----- settings -----

/// The parts of the settings section `cost-recovery.general` the write routes need, with the defaults of
/// `CostRecoverySettings`.
struct Config {
    offenses: Vec<String>,
    four_eyes: bool,
    cash_reference_required: bool,
    due_days: i64,
    reminder_days: i64,
}

async fn load_config(pool: &PgPool) -> ApiResult<Config> {
    let value: Option<Value> =
        sqlx::query_scalar(r#"select value from core.setting where section = 'cost-recovery.general'"#)
            .fetch_optional(pool)
            .await?;
    let value = value.unwrap_or_else(|| json!({}));
    Ok(Config {
        offenses: value
            .get("offenses")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|o| o.get("key").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        four_eyes: value.get("fourEyes").and_then(Value::as_bool).unwrap_or(false),
        cash_reference_required: value.get("cashReferenceRequired").and_then(Value::as_bool).unwrap_or(false),
        due_days: value.get("dueDays").and_then(Value::as_i64).unwrap_or(30),
        reminder_days: value
            .get("reminder")
            .and_then(|r| r.get("days"))
            .and_then(Value::as_i64)
            .unwrap_or(14),
    })
}

// ----- notice rows -----

/// A notice as the steps change it (Nest `NoticeEntity`); the PDF and the data copied from the incident stay out.
struct Notice {
    id: Uuid,
    number: String,
    incident_id: String,
    offense_key: String,
    debtors: Value,
    positions: Value,
    reasoning: String,
    remedy: String,
    cash_reference: String,
    status: String,
    submitted_at: Option<DateTime<Utc>>,
    submitted_by: Option<String>,
    submitted_by_id: Option<String>,
    last_edited_by: Option<String>,
    last_edited_by_id: Option<String>,
    issued_at: Option<DateTime<Utc>>,
    issued_by: Option<String>,
    due_on: Option<String>,
    handed_over_at: Option<DateTime<Utc>>,
    objection: Option<Value>,
    cancellation: Option<Value>,
    paid_on: Option<String>,
    payments: Value,
    reminders: Value,
    amends_id: Option<String>,
    amended_by_id: Option<String>,
    amended_by_number: Option<String>,
    version: i32,
}

const LOAD: &str = r#"select id, number, incident_id, offense_key, debtors, positions, reasoning, remedy, cash_reference,
    status, submitted_at, submitted_by, submitted_by_id, last_edited_by, last_edited_by_id, issued_at, issued_by,
    due_on, handed_over_at, objection, cancellation, paid_on, payments, reminders, amends_id, amended_by_id,
    amended_by_number, version
    from cost_recovery.notice where id = $1 for update"#;

impl Notice {
    fn from_row(r: &sqlx::postgres::PgRow) -> Notice {
        Notice {
            id: r.get("id"),
            number: r.get("number"),
            incident_id: r.get("incident_id"),
            offense_key: r.get("offense_key"),
            debtors: r.get("debtors"),
            positions: r.get("positions"),
            reasoning: r.get("reasoning"),
            remedy: r.get("remedy"),
            cash_reference: r.get("cash_reference"),
            status: r.get("status"),
            submitted_at: r.get("submitted_at"),
            submitted_by: r.get("submitted_by"),
            submitted_by_id: r.get("submitted_by_id"),
            last_edited_by: r.get("last_edited_by"),
            last_edited_by_id: r.get("last_edited_by_id"),
            issued_at: r.get("issued_at"),
            issued_by: r.get("issued_by"),
            due_on: r.get("due_on"),
            handed_over_at: r.get("handed_over_at"),
            objection: r.get("objection"),
            cancellation: r.get("cancellation"),
            paid_on: r.get("paid_on"),
            payments: r.get("payments"),
            reminders: r.get("reminders"),
            amends_id: r.get("amends_id"),
            amended_by_id: r.get("amended_by_id"),
            amended_by_number: r.get("amended_by_number"),
            version: r.get("version"),
        }
    }

    fn objection_pending(&self) -> bool {
        self.objection
            .as_ref()
            .and_then(|o| o.get("result"))
            .and_then(Value::as_str)
            == Some("pending")
    }

    /// Status of an issued notice that is not settled: an objection pending, handed over, or only issued.
    fn open_status(&self) -> &'static str {
        if self.objection_pending() {
            "objection"
        } else if self.handed_over_at.is_some() {
            "handed-over"
        } else {
            "issued"
        }
    }

    /// Paid in full: status `paid` with the day of the last payment; otherwise back to the open status.
    fn settle(&mut self) {
        // Cancelled notices keep their status (payments on them are refunded).
        if !IN_EFFECT.contains(&self.status.as_str()) {
            return;
        }
        let active: Vec<Value> = self
            .payments
            .as_array()
            .map(|a| a.iter().filter(|p| is_active_payment(p)).cloned().collect())
            .unwrap_or_default();
        let paid = paid_of(&Value::Array(active.clone()));
        let full = !active.is_empty() && paid >= total_of(&self.positions);
        self.paid_on = if full {
            active
                .iter()
                .filter(|p| p.get("amount").and_then(Value::as_f64).unwrap_or(0.0) > 0.0)
                .filter_map(|p| p.get("date").and_then(Value::as_str).map(str::to_string))
                .max()
        } else {
            None
        };
        self.status = if full && !self.objection_pending() {
            "paid".to_string()
        } else {
            self.open_status().to_string()
        };
    }

    fn push_payment(&mut self, payment: Value) {
        let mut payments = self.payments.as_array().cloned().unwrap_or_default();
        payments.push(payment);
        self.payments = Value::Array(payments);
    }
}

/// The notice locked for the change; `404` when unknown.
async fn load_notice(conn: &mut PgConnection, id: Uuid) -> ApiResult<Notice> {
    let row = sqlx::query(LOAD).bind(id).fetch_optional(conn).await?.ok_or_else(not_found)?;
    Ok(Notice::from_row(&row))
}

async fn save_notice(conn: &mut PgConnection, n: &Notice) -> ApiResult<()> {
    sqlx::query(
        r#"update cost_recovery.notice set
             offense_key = $2, debtors = $3, positions = $4, reasoning = $5, remedy = $6, cash_reference = $7,
             status = $8, submitted_at = $9, submitted_by = $10, submitted_by_id = $11, last_edited_by = $12,
             last_edited_by_id = $13, issued_at = $14, issued_by = $15, due_on = $16, handed_over_at = $17,
             objection = $18, cancellation = $19, paid_on = $20, payments = $21, reminders = $22,
             amended_by_id = $23, amended_by_number = $24
           where id = $1"#,
    )
    .bind(n.id)
    .bind(&n.offense_key)
    .bind(&n.debtors)
    .bind(&n.positions)
    .bind(&n.reasoning)
    .bind(&n.remedy)
    .bind(&n.cash_reference)
    .bind(&n.status)
    .bind(n.submitted_at)
    .bind(&n.submitted_by)
    .bind(&n.submitted_by_id)
    .bind(&n.last_edited_by)
    .bind(&n.last_edited_by_id)
    .bind(n.issued_at)
    .bind(&n.issued_by)
    .bind(&n.due_on)
    .bind(n.handed_over_at)
    .bind(&n.objection)
    .bind(&n.cancellation)
    .bind(&n.paid_on)
    .bind(&n.payments)
    .bind(&n.reminders)
    .bind(&n.amended_by_id)
    .bind(&n.amended_by_number)
    .execute(conn)
    .await?;
    Ok(())
}

/// The notice as the UI gets it (Nest `toNoticeDto`).
async fn notice_dto(conn: &mut PgConnection, id: Uuid) -> ApiResult<Value> {
    let sql = format!("select {NOTICE_COLUMNS} from cost_recovery.notice where id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id).fetch_optional(conn).await?.ok_or_else(not_found)?;
    Ok(to_notice_dto(&row, &berlin_today()))
}

/// Saves the changed notice with its history entry and returns it as the UI gets it.
async fn persist(conn: &mut PgConnection, actor: &HistoryActor, n: &Notice, before: &history::Fields) -> ApiResult<Value> {
    save_notice(conn, n).await?;
    finish_notice_update(conn, actor, n.id, before).await?;
    notice_dto(conn, n.id).await
}

/// Nest `transition`: the notice must be in one of the statuses (`409 cost-recovery.invalidTransition`); `change`
/// edits it; saved with history. Returns the notice DTO.
async fn transition(
    auth: &AuthState,
    user: &AuthedUser,
    id: Uuid,
    from: &[&str],
    change: impl FnOnce(&mut Notice) -> ApiResult<()>,
) -> ApiResult<Value> {
    let actor = HistoryActor::from(user);
    let mut tx = auth.db.pool.begin().await?;
    let mut n = load_notice(&mut tx, id).await?;
    if !from.contains(&n.status.as_str()) {
        return Err(conflict("cost-recovery.invalidTransition", json!({ "from": n.status })));
    }
    let before = history::load_fields(&mut tx, NOTICE, id, &[], NOTICE_HISTORY_SKIP)
        .await?
        .unwrap_or_default();
    change(&mut n)?;
    let dto = persist(&mut tx, &actor, &n, &before).await?;
    tx.commit().await?;
    Ok(dto)
}

// ----- incidents (read directly) -----

/// The incident for billing: assessed as chargeable in cost recovery, released for billing as an incident. The
/// row is share-locked: a concurrent un-release of the incident waits for the notice to be issued (and is then refused).
async fn incident_state(conn: &mut PgConnection, incident_id: &str) -> ApiResult<(bool, bool)> {
    let unknown = || not_found_with("cost-recovery.unknownIncident");
    let id = Uuid::parse_str(incident_id).map_err(|_| unknown())?;
    let row: Option<Option<DateTime<Utc>>> =
        sqlx::query_scalar("select billing_released_at from incidents.incident where id = $1 for share")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    let billing_released_at = row.ok_or_else(unknown)?;
    let chargeable: bool = sqlx::query_scalar(
        "select coalesce((select chargeable from cost_recovery.incident_assessment where incident_id = $1), false)",
    )
    .bind(incident_id)
    .fetch_one(&mut *conn)
    .await?;
    let statuses: Vec<String> = sqlx::query_scalar("select status from incidents.report where incident_id = $1")
        .bind(id)
        .fetch_all(&mut *conn)
        .await?;
    // The billing release of the incident presupposes reports that are all released for compensation; a report that
    // was unlocked afterwards (or added) takes the incident out of the release.
    let released = billing_released_at.is_some() && !statuses.is_empty() && statuses.iter().all(|s| s.starts_with("released"));
    Ok((chargeable, released))
}

/// Name below the signature: the person linked to the user, else the display name without a role in brackets.
async fn signer_name(conn: &mut PgConnection, user: &AuthedUser) -> ApiResult<String> {
    if let Some(person) = user.person_id.as_deref().and_then(|p| Uuid::parse_str(p).ok()) {
        let name: Option<(String, String)> =
            sqlx::query_as("select first_name, last_name from masterdata.person where id = $1")
                .bind(person)
                .fetch_optional(&mut *conn)
                .await?;
        if let Some((first, last)) = name {
            return Ok(format!("{first} {last}"));
        }
    }
    Ok(without_role(&user.display_name))
}

// ----- notice content -----

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DebtorIn {
    #[serde(default)]
    name: String,
    #[serde(default)]
    street: String,
    #[serde(default)]
    postal_code: String,
    #[serde(default)]
    city: String,
    #[serde(default)]
    role: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PositionIn {
    kind: String,
    label: String,
    quantity: f64,
    #[serde(default = "hours")]
    unit: String,
    rate: f64,
    amount: f64,
    #[serde(default)]
    computed_amount: Option<f64>,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    vehicle_id: Option<String>,
    #[serde(default)]
    persons: Option<i64>,
    #[serde(default)]
    hours_each: Option<f64>,
}

fn hours() -> String {
    "h".to_string()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoticeBody {
    #[serde(default)]
    version: Option<i32>,
    offense_key: String,
    debtors: Vec<DebtorIn>,
    positions: Vec<PositionIn>,
    reasoning: String,
    remedy: String,
    #[serde(default)]
    cash_reference: String,
}

struct NoticeFields {
    version: Option<i32>,
    offense_key: String,
    debtors: Value,
    positions: Value,
    reasoning: String,
    remedy: String,
    cash_reference: String,
}

/// A position as `Position` of the contracts stores it, and whether its amount differs without a reason.
fn position_value(index: usize, p: PositionIn) -> ApiResult<(Value, Option<String>)> {
    let at = |field: &str| format!("positions.{index}.{field}");
    if !POSITION_KINDS.contains(&p.kind.as_str()) {
        return Err(invalid(&at("kind"), "Invalid option"));
    }
    let label = text(&at("label"), &p.label, usize::MAX)?;
    if label.is_empty() {
        return Err(invalid(&at("label"), "Too small: expected string to have >=1 characters"));
    }
    if p.quantity < 0.0 {
        return Err(invalid(&at("quantity"), "Too small: expected number to be >=0"));
    }
    for (field, value) in [("rate", p.rate), ("amount", p.amount)] {
        check_money(&at(field), value)?;
        if value < 0.0 {
            return Err(invalid(&at(field), "Too small: expected number to be >=0"));
        }
    }
    if let Some(computed) = p.computed_amount {
        check_money(&at("computedAmount"), computed)?;
    }
    if p.persons.is_some_and(|n| n < 0) {
        return Err(invalid(&at("persons"), "Too small: expected number to be >=0"));
    }
    if p.hours_each.is_some_and(|h| h < 0.0) {
        return Err(invalid(&at("hoursEach"), "Too small: expected number to be >=0"));
    }
    let reason = text(&at("reason"), &p.reason, usize::MAX)?;
    let expected = p.computed_amount.unwrap_or_else(|| round2(p.quantity * p.rate));
    let missing_reason = (round2(p.amount) != round2(expected) && reason.is_empty()).then(|| label.clone());
    let value = json!({
        "kind": p.kind,
        "label": label,
        "quantity": num(p.quantity),
        "unit": p.unit,
        "rate": num(p.rate),
        "amount": num(p.amount),
        "computedAmount": p.computed_amount.map(num),
        "reason": reason,
        "category": p.category,
        "vehicleId": p.vehicle_id,
        "persons": p.persons,
        "hoursEach": p.hours_each.map(num),
    });
    Ok((value, missing_reason))
}

/// `NoticeInput` (debtors may still lack a name in a draft). The labels of positions whose amount differs from the
/// calculated one without a reason come second.
fn notice_fields(body: NoticeBody) -> ApiResult<(NoticeFields, Vec<String>)> {
    if body.offense_key.is_empty() {
        return Err(invalid("offenseKey", "Too small: expected string to have >=1 characters"));
    }
    let mut debtors = Vec::new();
    for (index, d) in body.debtors.iter().enumerate() {
        let at = |field: &str| format!("debtors.{index}.{field}");
        debtors.push(json!({
            "name": text(&at("name"), &d.name, usize::MAX)?,
            "street": text(&at("street"), &d.street, usize::MAX)?,
            "postalCode": text(&at("postalCode"), &d.postal_code, usize::MAX)?,
            "city": text(&at("city"), &d.city, usize::MAX)?,
            "role": text(&at("role"), &d.role, usize::MAX)?,
        }));
    }
    let mut positions = Vec::new();
    let mut missing = Vec::new();
    for (index, p) in body.positions.into_iter().enumerate() {
        let (value, missing_reason) = position_value(index, p)?;
        positions.push(value);
        missing.extend(missing_reason);
    }
    Ok((
        NoticeFields {
            version: body.version,
            offense_key: body.offense_key,
            debtors: Value::Array(debtors),
            positions: Value::Array(positions),
            reasoning: body.reasoning,
            remedy: body.remedy,
            cash_reference: text("cashReference", &body.cash_reference, usize::MAX)?,
        },
        missing,
    ))
}

/// Content of a notice the four-eyes principle protects (the cash reference of the treasury is not part of it).
fn protected_content(offense: &str, debtors: &Value, positions: &Value, reasoning: &str, remedy: &str) -> Value {
    canonical(&json!([offense, debtors, positions, reasoning, remedy]))
}

// ----- notices -----

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateBody {
    incident_id: String,
    /// The reason why the incident is chargeable (the assessment): required unless the incident was already assessed
    /// as chargeable with a reason.
    #[serde(default)]
    chargeable_reason: Option<String>,
    /// The legal ground (Tatbestand) chosen when creating; without it the preselection of the incident or the suggestion counts.
    #[serde(default)]
    offense_key: Option<String>,
}

/// Longest reason of an assessment.
const MAX_REASON: usize = 1000;

/// A draft for an incident; whoever creates it assesses the incident as chargeable with a reason (given now, or the
/// stored one of an earlier assessment). The settings need legal grounds, legal basis, regulation and legal remedy.
async fn create_notice(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let input: CreateBody = parse_body(body)?;
    let config = settings::load_config(&auth.db.pool).await?;
    let missing = config.missing_configuration();
    if !missing.is_empty() {
        return Err(conflict(
            "cost-recovery.notConfigured",
            json!({ "missing": missing }),
        ));
    }
    let incident = load_incident(&auth.db.pool, &input.incident_id).await?;
    let given = input.chargeable_reason.as_deref().map(str::trim).filter(|r| !r.is_empty());
    if given.is_some_and(|r| r.chars().count() > MAX_REASON) {
        return Err(invalid("chargeableReason", "Too big: expected string to have <=1000 characters"));
    }
    // `""` clears the preselected legal ground; absent leaves it as it is.
    let clear_offense = input.offense_key.as_deref() == Some("");
    let chosen_offense = input.offense_key.as_deref().filter(|k| !k.is_empty());
    if let Some(key) = chosen_offense {
        if config.offense(key).is_none() {
            return Err(bad("cost-recovery.unknownOffense", json!({})));
        }
    }
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let stored: Option<(bool, String)> = sqlx::query_as(
        "select chargeable, reason from cost_recovery.incident_assessment where incident_id = $1 for update",
    )
    .bind(&input.incident_id)
    .fetch_optional(&mut *tx)
    .await?;
    let reason = match (given, stored) {
        (Some(reason), _) => reason.to_string(),
        (None, Some((true, reason))) if !reason.trim().is_empty() => reason,
        _ => return Err(invalid("chargeableReason", "Reason required")),
    };
    let open: i64 = sqlx::query_scalar(
        "select count(*) from cost_recovery.notice where incident_id = $1 and status <> all($2)",
    )
    .bind(&input.incident_id)
    .bind(ENDED.iter().copied().map(str::to_string).collect::<Vec<_>>())
    .fetch_one(&mut *tx)
    .await?;
    if open > 0 {
        return Err(conflict("cost-recovery.noticeExists", json!({})));
    }
    incident_assessment::upsert(&mut tx, &actor, &input.incident_id, true, &reason, &user.display_name).await?;
    if let Some(key) = chosen_offense {
        apply_offense(&mut tx, &actor, &user.display_name, &input.incident_id, Some(key.to_string())).await?;
    } else if clear_offense {
        apply_offense(&mut tx, &actor, &user.display_name, &input.incident_id, None).await?;
    }
    let chosen: Option<String> = sqlx::query_scalar(
        "select offense_key from cost_recovery.incident_offense where incident_id = $1",
    )
    .bind(&input.incident_id)
    .fetch_optional(&mut *tx)
    .await?;
    let offense_key = chosen
        .or_else(|| {
            suggest_offense(incident.false_alarm_type.as_deref(), &incident.compensation_kind)
                .map(str::to_string)
        })
        .or_else(|| config.offenses.first().map(|o| o.key.clone()))
        .unwrap_or_default();
    let offense = config.offense(&offense_key);
    let basis = offense
        .map(|o| o.legal_basis.as_str())
        .unwrap_or(config.default_legal_basis.as_str());
    let debtors = Value::Array(build_debtors(&auth.db.pool, &incident).await?);
    let year = berlin_date(incident.alarmed_at)[..4].to_string();
    let used: Vec<String> = sqlx::query_scalar(
        "select number from cost_recovery.notice where number like $1",
    )
    .bind(format!("KE-{year}-%"))
    .fetch_all(&mut *tx)
    .await?;
    let highest = used
        .iter()
        .filter_map(|n| n.split('-').nth(2)?.parse::<u32>().ok())
        .max()
        .unwrap_or(0);
    let (positions, guests_not_charged) = calculate(&auth.db.pool, &incident, &config).await?;
    let id = Uuid::now_v7();
    let number = format!("KE-{year}-{:03}", highest + 1);
    sqlx::query(
        r#"insert into cost_recovery.notice
             (id, number, incident_id, dispatch_number, alarm_keyword, alarmed_at, location, offense_key,
              debtors, positions, guests_not_charged, reasoning, remedy, cash_reference, status,
              payments, reminders, created_at, version)
           values
             ($1, $2, $3, $4, $5, $6, $7, $8,
              $9, $10, $11, $12, $13, '', 'draft',
              '[]'::jsonb, '[]'::jsonb, now(), 1)"#,
    )
    .bind(id)
    .bind(&number)
    .bind(&input.incident_id)
    .bind(&incident.dispatch_number)
    .bind(&incident.alarm_keyword)
    .bind(incident.alarmed_at)
    .bind(&incident.location)
    .bind(&offense_key)
    .bind(&debtors)
    .bind(Value::Array(positions))
    .bind(guests_not_charged)
    .bind(fill_template(&config.reasoning, &incident, basis))
    .bind(&config.remedy)
    .execute(&mut *tx)
    .await?;
    history::record_created_skipping(&mut tx, &actor, NOTICE, id, None, &[], NOTICE_CREATE_SKIP).await?;
    let dto = notice_dto(&mut tx, id).await?;
    tx.commit().await?;
    created(dto)
}

/// Calculates the positions again from the incident. Positions added by hand stay; a position whose calculation is
/// unchanged keeps its deviation (amount, rate category, reason).
async fn recalculate(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let id = notice_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let mut n = load_notice(&mut tx, id).await?;
    if n.status != "draft" {
        return Err(conflict("cost-recovery.notEditable", json!({ "status": n.status })));
    }
    let incident = load_incident(&auth.db.pool, &n.incident_id).await?;
    let config = settings::load_config(&auth.db.pool).await?;
    let current = n.positions.as_array().cloned().unwrap_or_default();
    let manual: Vec<Value> = current
        .iter()
        .filter(|p| p.get("computedAmount").map_or(true, Value::is_null))
        .cloned()
        .collect();
    let mut deviations = std::collections::HashMap::new();
    for p in &current {
        if p.get("computedAmount").map_or(true, Value::is_null) {
            continue;
        }
        let reason = p.get("reason").and_then(Value::as_str).unwrap_or("").trim();
        let amount = p.get("amount").and_then(Value::as_f64).unwrap_or(0.0);
        let computed = p.get("computedAmount").and_then(Value::as_f64).unwrap_or(0.0);
        if !reason.is_empty() && round2(amount) != round2(computed) {
            deviations.insert(position_key(p), p.clone());
        }
    }
    let (positions, guests_not_charged) = calculate(&auth.db.pool, &incident, &config).await?;
    let kept: Vec<Value> = positions
        .into_iter()
        .map(|p| {
            let key = position_key(&p);
            if let Some(before) = deviations.get(&key) {
                let before_computed = before.get("computedAmount").and_then(Value::as_f64).unwrap_or(0.0);
                let now_computed = p.get("computedAmount").and_then(Value::as_f64).unwrap_or(0.0);
                if round2(before_computed) == round2(now_computed) {
                    return before.clone();
                }
            }
            p
        })
        .chain(manual)
        .collect();
    let before = history::load_fields(&mut tx, NOTICE, id, &[], NOTICE_HISTORY_SKIP)
        .await?
        .unwrap_or_default();
    n.positions = Value::Array(kept);
    sqlx::query("update cost_recovery.notice set positions = $2, guests_not_charged = $3 where id = $1")
        .bind(n.id)
        .bind(&n.positions)
        .bind(guests_not_charged)
        .execute(&mut *tx)
        .await?;
    finish_notice_update(&mut tx, &actor, id, &before).await?;
    let dto = notice_dto(&mut tx, id).await?;
    tx.commit().await?;
    ok(dto)
}

/// Saves a draft or a notice in review. A change of the content in review (not only the cash reference) is
/// remembered: with the four-eyes principle, whoever changed it cannot issue it.
async fn update_notice(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let (input, missing_reasons) = notice_fields(parse_body(body)?)?;
    let id = notice_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let mut n = load_notice(&mut tx, id).await?;
    forga_core::access::assert_version(n.version, input.version)?;
    if n.status != "draft" && n.status != "review" {
        return Err(conflict("cost-recovery.notEditable", json!({ "status": n.status })));
    }
    let config = load_config(&auth.db.pool).await?;
    if !config.offenses.contains(&input.offense_key) {
        return Err(bad("cost-recovery.unknownOffense", json!({})));
    }
    if !missing_reasons.is_empty() {
        return Err(bad("cost-recovery.reasonMissing", json!({ "positions": missing_reasons })));
    }
    let before = history::load_fields(&mut tx, NOTICE, id, &[], NOTICE_HISTORY_SKIP)
        .await?
        .unwrap_or_default();
    let changed = protected_content(&n.offense_key, &n.debtors, &n.positions, &n.reasoning, &n.remedy)
        != protected_content(&input.offense_key, &input.debtors, &input.positions, &input.reasoning, &input.remedy);
    n.offense_key = input.offense_key;
    n.debtors = input.debtors;
    n.positions = input.positions;
    n.reasoning = input.reasoning;
    n.remedy = input.remedy;
    n.cash_reference = input.cash_reference;
    if changed && n.status == "review" {
        n.last_edited_by = Some(user.display_name.clone());
        n.last_edited_by_id = Some(user.id.to_string());
    }
    let dto = persist(&mut tx, &actor, &n, &before).await?;
    tx.commit().await?;
    ok(dto)
}

/// For review: needs a debtor with name; remembers who submitted it (four-eyes principle).
async fn submit(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let id = notice_id(&id)?;
    let dto = transition(&auth, &user, id, &["draft"], |n| {
        let debtors = n.debtors.as_array().cloned().unwrap_or_default();
        if debtors.is_empty() {
            return Err(bad("cost-recovery.debtorMissing", json!({})));
        }
        if debtors
            .iter()
            .any(|d| d.get("name").and_then(Value::as_str).unwrap_or("").trim().is_empty())
        {
            return Err(bad("cost-recovery.debtorIncomplete", json!({})));
        }
        n.status = "review".into();
        n.submitted_at = Some(Utc::now());
        n.submitted_by = Some(user.display_name.clone());
        n.submitted_by_id = Some(user.id.to_string());
        n.last_edited_by = None;
        n.last_edited_by_id = None;
        Ok(())
    })
    .await?;
    logged(&auth.db.pool, &user, "notice-submitted", &dto, json!({})).await?;
    ok(dto)
}

async fn return_to_draft(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let id = notice_id(&id)?;
    let dto = transition(&auth, &user, id, &["review"], |n| {
        n.status = "draft".into();
        n.submitted_at = None;
        n.submitted_by = None;
        n.submitted_by_id = None;
        n.last_edited_by = None;
        n.last_edited_by_id = None;
        Ok(())
    })
    .await?;
    ok(dto)
}

/// Issues the notice: only for an incident still chargeable released for billing (incident release), by someone
/// other than the submitter and the last editor in review when the four-eyes principle is on, with the cash reference
/// when it is required. Due date, PDF stored, event `cost-recovery.notice.issued`; an issued amendment replaces its
/// original.
async fn issue(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let id = notice_id(&id)?;
    let config = load_config(&auth.db.pool).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let mut n = load_notice(&mut tx, id).await?;
    let (chargeable, released) = incident_state(&mut tx, &n.incident_id).await?;
    let signer = signer_name(&mut tx, &user).await?;
    if n.status != "review" {
        return Err(conflict("cost-recovery.invalidTransition", json!({ "from": n.status })));
    }
    if !chargeable {
        return Err(conflict("cost-recovery.notChargeable", json!({})));
    }
    if !released {
        return Err(conflict("cost-recovery.notReleased", json!({})));
    }
    let me = user.id.to_string();
    if config.four_eyes && (n.submitted_by_id.as_deref() == Some(me.as_str()) || n.last_edited_by_id.as_deref() == Some(me.as_str())) {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "cost-recovery.fourEyes"));
    }
    if total_of(&n.positions) <= 0.0 {
        return Err(bad("cost-recovery.totalZero", json!({})));
    }
    let number_of = |p: &Value, key: &str| p.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    if n.positions
        .as_array()
        .is_some_and(|list| list.iter().any(|p| number_of(p, "rate") == 0.0 && number_of(p, "amount") == 0.0))
    {
        return Err(bad("cost-recovery.rateMissing", json!({})));
    }
    if n.remedy.trim().is_empty() {
        return Err(bad("cost-recovery.remedyMissing", json!({})));
    }
    if config.cash_reference_required && n.cash_reference.is_empty() {
        return Err(bad("cost-recovery.cashReferenceMissing", json!({})));
    }
    if !n.cash_reference.is_empty() {
        // Payments are matched by the cash reference: it may belong to one notice in effect only (an amendment takes
        // over the one of its original).
        let others: i64 = sqlx::query_scalar(
            r#"select count(*) from cost_recovery.notice
               where cash_reference = $1 and id <> $2 and ($3::text is null or id::text <> $3)
                 and status = any($4)"#,
        )
        .bind(&n.cash_reference)
        .bind(n.id)
        .bind(&n.amends_id)
        .bind(OPEN.iter().copied().chain(["paid"]).map(str::to_string).collect::<Vec<_>>())
        .fetch_one(&mut *tx)
        .await?;
        if others > 0 {
            return Err(conflict("cost-recovery.cashReferenceUsed", json!({ "cashReference": n.cash_reference })));
        }
    }
    let paid_before =
        letters::paid_on_original(&auth.db.pool, n.amends_id.as_deref(), n.issued_at).await?;
    let before = history::load_fields(&mut tx, NOTICE, id, &[], NOTICE_HISTORY_SKIP)
        .await?
        .unwrap_or_default();
    let issued_at = Utc::now();
    n.status = "issued".into();
    n.issued_at = Some(issued_at);
    n.issued_by = Some(signer);
    n.due_on = Some(berlin_date(issued_at + Duration::seconds(config.due_days * 86_400)));
    save_notice(&mut tx, &n).await?;
    // Nest `issue`: render + store PDF in the same flush as status=issued (atomic).
    let pdf = letters::render_for_issue(&mut tx, &auth.db.pool, id, paid_before).await?;
    sqlx::query("update cost_recovery.notice set pdf = $2 where id = $1")
        .bind(id)
        .bind(pdf)
        .execute(&mut *tx)
        .await?;
    finish_notice_update(&mut tx, &actor, id, &before).await?;
    let mut dto = notice_dto(&mut tx, id).await?;
    if let Some(original_id) = n.amends_id.as_deref().and_then(|o| Uuid::parse_str(o).ok()) {
        dto = replace_original(&mut tx, &actor, &n, original_id).await?;
    }
    tx.commit().await?;

    events::publish(
        &EventContext::from(&auth),
        names::COST_RECOVERY_NOTICE_ISSUED,
        json!({
            "noticeId": dto["id"],
            "incidentId": dto["incidentId"],
            "total": dto["total"],
        }),
    )
    .await;
    logged(
        &auth.db.pool,
        &user,
        "notice-issued",
        &dto,
        json!({ "total": dto["total"], "amends": dto["amends"].get("number").cloned().unwrap_or(Value::Null) }),
    )
    .await?;
    ok(dto)
}

/// An issued amendment replaces its original, which stays as document but no longer counts. Payments on the original
/// are carried over, so the balance of the amendment is right.
async fn replace_original(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    amendment: &Notice,
    original_id: Uuid,
) -> ApiResult<Value> {
    let Some(row) = sqlx::query(LOAD).bind(original_id).fetch_optional(&mut *conn).await? else {
        return notice_dto(conn, amendment.id).await;
    };
    let mut original = Notice::from_row(&row);
    let before = history::load_fields(conn, NOTICE, original.id, &[], NOTICE_HISTORY_SKIP)
        .await?
        .unwrap_or_default();
    original.status = "amended".into();
    original.amended_by_id = Some(amendment.id.to_string());
    original.amended_by_number = Some(amendment.number.clone());
    let carried: Vec<Value> = original
        .payments
        .as_array()
        .map(|list| {
            list.iter()
                .filter(|p| p.get("reversal").is_none_or(Value::is_null))
                .map(|p| {
                    let mut payment = p.clone();
                    let note = p.get("note").and_then(Value::as_str).unwrap_or("");
                    let note = [note.to_string(), format!("aus {}", original.number)]
                        .into_iter()
                        .filter(|part| !part.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · ");
                    payment["id"] = json!(Uuid::now_v7().to_string());
                    payment["note"] = json!(note);
                    payment
                })
                .collect()
        })
        .unwrap_or_default();
    save_notice(conn, &original).await?;
    finish_notice_update(conn, actor, original.id, &before).await?;
    if carried.is_empty() {
        return notice_dto(conn, amendment.id).await;
    }
    let mut notice = load_notice(conn, amendment.id).await?;
    let before = history::load_fields(conn, NOTICE, notice.id, &[], NOTICE_HISTORY_SKIP)
        .await?
        .unwrap_or_default();
    let mut payments = notice.payments.as_array().cloned().unwrap_or_default();
    payments.extend(carried);
    notice.payments = Value::Array(payments);
    notice.settle();
    persist(conn, actor, &notice, &before).await
}

/// Hands one notice in effect over to the treasury (also when already paid or in objection); only once.
async fn hand_over(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let id = notice_id(&id)?;
    let dto = transition(&auth, &user, id, IN_EFFECT, |n| {
        if n.handed_over_at.is_some() {
            return Err(conflict("cost-recovery.invalidTransition", json!({ "from": n.status })));
        }
        n.handed_over_at = Some(Utc::now());
        if n.status == "issued" {
            n.status = "handed-over".into();
        }
        Ok(())
    })
    .await?;
    logged(&auth.db.pool, &user, "notice-handed-over", &dto, json!({})).await?;
    ok(dto)
}

/// Amendment notice (Änderungsbescheid) for an issued notice, also a paid one: a draft copy with the number of the
/// original plus `-Ä1`, `-Ä2` … Issuing it replaces the original (status `amended`). One open amendment per notice.
async fn amend(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let id = notice_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let original = load_notice(&mut tx, id).await?;
    if !IN_EFFECT.contains(&original.status.as_str()) {
        return Err(conflict("cost-recovery.notAmendable", json!({ "status": original.status })));
    }
    let open: i64 = sqlx::query_scalar(
        "select count(*) from cost_recovery.notice where amends_id = $1 and status in ('draft', 'review')",
    )
    .bind(id.to_string())
    .fetch_one(&mut *tx)
    .await?;
    if open > 0 {
        return Err(conflict("cost-recovery.amendmentOpen", json!({})));
    }
    let count: i64 = sqlx::query_scalar("select count(*) from cost_recovery.notice where amends_id = $1")
        .bind(id.to_string())
        .fetch_one(&mut *tx)
        .await?;
    let base = match original.number.rfind("-Ä") {
        Some(at) if original.number[at + "-Ä".len()..].chars().all(|c| c.is_ascii_digit())
            && at + "-Ä".len() < original.number.len() =>
        {
            original.number[..at].to_string()
        }
        _ => original.number.clone(),
    };
    let amendment_id = Uuid::now_v7();
    sqlx::query(
        r#"insert into cost_recovery.notice
             (id, number, incident_id, dispatch_number, alarm_keyword, alarmed_at, location, offense_key, debtors,
              positions, guests_not_charged, reasoning, remedy, cash_reference, status, amends_id, amends_number,
              created_at, version)
           select $2, $3, incident_id, dispatch_number, alarm_keyword, alarmed_at, location, offense_key, debtors,
              positions, guests_not_charged, reasoning, remedy, cash_reference, 'draft', $4, $5, now(), 1
           from cost_recovery.notice where id = $1"#,
    )
    .bind(id)
    .bind(amendment_id)
    .bind(format!("{base}-Ä{}", count + 1))
    .bind(id.to_string())
    .bind(&original.number)
    .execute(&mut *tx)
    .await?;
    history::record_created_skipping(&mut tx, &actor, NOTICE, amendment_id, None, &[], AMENDMENT_CREATE_SKIP).await?;
    let dto = notice_dto(&mut tx, amendment_id).await?;
    tx.commit().await?;
    logged(
        &auth.db.pool,
        &user,
        "amendment-created",
        &dto,
        json!({ "amends": original.number }),
    )
    .await?;
    created(dto)
}

// ----- payments -----

#[derive(Deserialize)]
struct PaymentBody {
    date: String,
    amount: f64,
    #[serde(default)]
    note: String,
}

/// `PaymentInput` / `RefundInput`: a day, a positive amount in cents, a note.
fn payment_fields(body: Value) -> ApiResult<(String, f64, String)> {
    let input: PaymentBody = parse_body(body)?;
    check_date("date", &input.date)?;
    check_money("amount", input.amount)?;
    if input.amount <= 0.0 {
        return Err(invalid("amount", "Too small: expected number to be >0"));
    }
    Ok((input.date, input.amount, text("note", &input.note, usize::MAX)?))
}

/// A payment on or after the day of issue and not in the future.
fn check_payment_date(n: &Notice, date: &str) -> ApiResult<()> {
    let issued = n.issued_at.map(berlin_date).unwrap_or_default();
    if date < issued.as_str() {
        return Err(bad("cost-recovery.paymentBeforeIssue", json!({})));
    }
    if date > berlin_today().as_str() {
        return Err(bad("cost-recovery.paymentInFuture", json!({})));
    }
    Ok(())
}

/// A payment (also partial) on or after the day of issue and not in the future; an overpayment shows as negative
/// balance.
async fn add_payment(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let (date, amount, note) = payment_fields(body)?;
    let id = notice_id(&id)?;
    let dto = transition(&auth, &user, id, &["issued", "handed-over", "objection", "paid"], |n| {
        check_payment_date(n, &date)?;
        n.push_payment(json!({
            "id": Uuid::now_v7().to_string(),
            "date": date,
            "amount": num(round2(amount)),
            "note": note,
            "recordedBy": user.display_name,
            "reversal": null,
        }));
        n.settle();
        Ok(())
    })
    .await?;
    logged(
        &auth.db.pool,
        &user,
        "payment-recorded",
        &dto,
        json!({ "date": date, "amount": num(round2(amount)) }),
    )
    .await?;
    ok(dto)
}

/// Refund of an overpayment (or of payments on a cancelled notice), recorded as a negative payment; at most the
/// amount due.
async fn refund(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, REFUND).await?;
    let (date, amount, note) = payment_fields(body)?;
    let id = notice_id(&id)?;
    let dto = transition(&auth, &user, id, IN_EFFECT_OR_CANCELLED, |n| {
        let due = refund_due(&n.status, &n.positions, &n.payments);
        if due <= 0.0 {
            return Err(conflict("cost-recovery.noRefundDue", json!({})));
        }
        if round2(amount) > due {
            return Err(bad("cost-recovery.refundTooHigh", json!({ "due": format!("{due:.2}") })));
        }
        check_payment_date(n, &date)?;
        n.push_payment(json!({
            "id": Uuid::now_v7().to_string(),
            "date": date,
            "amount": num(-round2(amount)),
            "note": if note.is_empty() { "Erstattung".to_string() } else { note.clone() },
            "recordedBy": user.display_name,
            "reversal": null,
        }));
        n.settle();
        Ok(())
    })
    .await?;
    logged(
        &auth.db.pool,
        &user,
        "refund-recorded",
        &dto,
        json!({ "date": date, "amount": num(round2(amount)) }),
    )
    .await?;
    ok(dto)
}

#[derive(Deserialize)]
struct ReasonBody {
    reason: String,
}

/// `{ reason }` with at least 3 characters after trimming.
fn reason_of(body: Value) -> ApiResult<String> {
    let input: ReasonBody = parse_body(body)?;
    let reason = text("reason", &input.reason, usize::MAX)?;
    if reason.chars().count() < 3 {
        return Err(invalid("reason", "Too small: expected string to have >=3 characters"));
    }
    Ok(reason)
}

/// Reverses a payment (e.g. booked to the wrong notice), with reason; a paid notice becomes open again.
async fn reverse_payment(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, payment_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let reason = reason_of(body)?;
    let id = notice_id(&id)?;
    let dto = transition(&auth, &user, id, IN_EFFECT_OR_CANCELLED, |n| {
        let mut payments = n.payments.as_array().cloned().unwrap_or_default();
        let payment = payments
            .iter_mut()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(payment_id.as_str()))
            .ok_or_else(|| not_found_with("cost-recovery.unknownPayment"))?;
        if !payment.get("reversal").is_none_or(Value::is_null) {
            return Err(conflict("cost-recovery.paymentReversed", json!({})));
        }
        payment["reversal"] = json!({ "date": berlin_today(), "reason": reason, "by": user.display_name });
        n.payments = Value::Array(payments);
        n.settle();
        Ok(())
    })
    .await?;
    logged(
        &auth.db.pool,
        &user,
        "payment-reversed",
        &dto,
        json!({ "paymentId": payment_id, "reason": reason }),
    )
    .await?;
    ok(dto)
}

/// Records a payment reminder for an overdue notice with a new payment term; the letter is `GET …/reminders/:index/pdf`.
async fn remind(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let id = notice_id(&id)?;
    let config = load_config(&auth.db.pool).await?;
    let signer = {
        let mut conn = auth.db.pool.acquire().await?;
        signer_name(&mut conn, &user).await?
    };
    let today = berlin_today();
    let due_on = berlin_date(Utc::now() + Duration::seconds(config.reminder_days * 86_400));
    let dto = transition(&auth, &user, id, &["issued", "handed-over"], |n| {
        let overdue = is_overdue(
            &n.status,
            n.due_on.as_deref(),
            &n.reminders,
            &n.positions,
            &n.payments,
            &today,
        );
        if !overdue {
            return Err(conflict("cost-recovery.notOverdue", json!({})));
        }
        let mut reminders = n.reminders.as_array().cloned().unwrap_or_default();
        reminders.push(json!({ "date": today, "dueOn": due_on, "by": signer }));
        n.reminders = Value::Array(reminders);
        Ok(())
    })
    .await?;
    logged(&auth.db.pool, &user, "reminder-recorded", &dto, json!({ "dueOn": due_on })).await?;
    ok(dto)
}

// ----- objection, discard, cancel, delete -----

#[derive(Deserialize)]
struct ObjectionBody {
    date: String,
    result: String,
    #[serde(default)]
    note: String,
}

/// Objection, also against a paid notice: upheld lifts the notice (payments are then refunded); rejected restores the
/// status before the objection (issued or handed over, or paid).
async fn objection(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let input: ObjectionBody = parse_body(body)?;
    check_date("date", &input.date)?;
    if !["pending", "upheld", "rejected"].contains(&input.result.as_str()) {
        return Err(invalid("result", "Invalid option: expected one of \"pending\"|\"upheld\"|\"rejected\""));
    }
    let note = text("note", &input.note, usize::MAX)?;
    let id = notice_id(&id)?;
    let dto = transition(&auth, &user, id, IN_EFFECT, |n| {
        n.objection = Some(json!({ "date": input.date, "result": input.result, "note": note }));
        if input.result == "upheld" {
            n.status = "cancelled".into();
            n.cancellation = Some(json!({
                "date": input.date,
                "reason": format!("Widerspruch abgeholfen: {note}"),
            }));
            return Ok(());
        }
        n.status = n.open_status().into();
        n.settle();
        Ok(())
    })
    .await?;
    logged(&auth.db.pool, &user, "objection-recorded", &dto, json!({ "result": input.result })).await?;
    ok(dto)
}

#[derive(Deserialize)]
struct DiscardBody {
    #[serde(default)]
    reason: String,
}

/// Discards a draft or a notice in review (never issued); the reason is optional.
async fn discard(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let input: DiscardBody = parse_body(body)?;
    let reason = text("reason", &input.reason, usize::MAX)?;
    let id = notice_id(&id)?;
    let dto = transition(&auth, &user, id, &["draft", "review"], |n| {
        n.status = "discarded".into();
        n.cancellation = Some(json!({ "date": berlin_today(), "reason": reason }));
        Ok(())
    })
    .await?;
    logged(&auth.db.pool, &user, "notice-discarded", &dto, json!({ "reason": reason })).await?;
    ok(dto)
}

/// Lifts an issued notice (Aufhebung), e.g. waiver for undue hardship, also a paid one (payments are then refunded).
async fn cancel(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let reason = reason_of(body)?;
    let id = notice_id(&id)?;
    let dto = transition(&auth, &user, id, IN_EFFECT, |n| {
        n.status = "cancelled".into();
        n.cancellation = Some(json!({ "date": berlin_today(), "reason": reason }));
        Ok(())
    })
    .await?;
    logged(&auth.db.pool, &user, "notice-cancelled", &dto, json!({ "reason": reason })).await?;
    ok(dto)
}

/// Deletes a draft (never submitted or issued); its file number may be used again.
async fn remove_notice(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let id = notice_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let n = load_notice(&mut tx, id).await?;
    if n.status != "draft" {
        return Err(conflict("cost-recovery.notDraft", json!({ "status": n.status })));
    }
    let dto = notice_dto(&mut tx, id).await?;
    sqlx::query("delete from cost_recovery.notice where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    history::record_deleted(&mut tx, &actor, NOTICE, id, None).await?;
    tx.commit().await?;
    logged(&auth.db.pool, &user, "notice-deleted", &dto, json!({})).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ----- assessment of an incident -----

/// The assessment of an incident as chargeable or not, with the reason and optionally the legal ground (Tatbestand):
/// made by whoever prepares notices (`cost-recovery.write`). Chargeable needs a reason. Draft and review can still change it; it is locked once a notice
/// is in effect, and "not chargeable" needs the draft to be deleted or discarded first.
async fn set_assessment(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(incident_id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let chargeable = match body.get("chargeable") {
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(invalid("chargeable", "Invalid input: expected boolean")),
        None => return Err(forga_core::error::missing_field("chargeable")),
    };
    // `offenseKey`: absent = unchanged, `null` = clear, a key = choose that legal ground (only for a chargeable incident).
    let offense = match body.get("offenseKey") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(key)) if !key.is_empty() => Some(Some(key.clone())),
        Some(Value::String(_)) => return Err(invalid("offenseKey", "Too small: expected string to have >=1 characters")),
        Some(_) => return Err(invalid("offenseKey", "Invalid input")),
    };
    if let Some(Some(key)) = &offense {
        if !chargeable {
            return Err(conflict("cost-recovery.notChargeable", json!({})));
        }
        if !load_config(&auth.db.pool).await?.offenses.contains(key) {
            return Err(bad("cost-recovery.unknownOffense", json!({})));
        }
    }
    let reason = body.get("chargeableReason").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if chargeable && reason.is_empty() {
        return Err(invalid("chargeableReason", "Reason required"));
    }
    if reason.chars().count() > MAX_REASON {
        return Err(invalid("chargeableReason", "Too big: expected string to have <=1000 characters"));
    }
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    incident_state(&mut tx, &incident_id).await?;
    // Lock the assessment row first (like creating a notice), so concurrent changes see each other.
    sqlx::query("select 1 from cost_recovery.incident_assessment where incident_id = $1 for update")
        .bind(&incident_id)
        .fetch_optional(&mut *tx)
        .await?;
    let statuses: Vec<String> = sqlx::query_scalar("select status from cost_recovery.notice where incident_id = $1")
        .bind(&incident_id)
        .fetch_all(&mut *tx)
        .await?;
    if statuses.iter().any(|s| IN_EFFECT.contains(&s.as_str())) {
        return Err(conflict("cost-recovery.assessmentLocked", json!({})));
    }
    if !chargeable && statuses.iter().any(|s| !ENDED.contains(&s.as_str())) {
        return Err(conflict("cost-recovery.noticeExists", json!({})));
    }
    incident_assessment::upsert(&mut tx, &actor, &incident_id, chargeable, &reason, &user.display_name).await?;
    if let Some(offense) = offense {
        apply_offense(&mut tx, &actor, &user.display_name, &incident_id, offense).await?;
    }
    tx.commit().await?;
    ok(json!({ "chargeable": chargeable, "reason": reason }))
}

// ----- legal ground of an incident -----

/// The preselected legal ground of an incident (the notice starts with it instead of the suggestion); `None` clears it.
/// Part of the assessment: made together with it, by whoever prepares notices.
async fn apply_offense(
    tx: &mut PgConnection,
    actor: &HistoryActor,
    set_by: &str,
    incident_id: &str,
    offense_key: Option<String>,
) -> ApiResult<()> {
    let before = offense_fields(&mut *tx, incident_id).await?;
    let Some(key) = offense_key else {
        if before.is_some() {
            sqlx::query("delete from cost_recovery.incident_offense where incident_id = $1")
                .bind(incident_id)
                .execute(&mut *tx)
                .await?;
            record_offense(&mut *tx, actor, incident_id, history::DELETED, json!({})).await?;
        }
        return Ok(());
    };
    match before {
        Some(before) => {
            sqlx::query(
                r#"update cost_recovery.incident_offense
                   set offense_key = $2, set_by = $3, set_at = now() where incident_id = $1"#,
            )
            .bind(incident_id)
            .bind(&key)
            .bind(set_by)
            .execute(&mut *tx)
            .await?;
            // MikroORM issues no update (and `setAt` stays) when nothing changed.
            let after = offense_fields(&mut *tx, incident_id).await?.unwrap_or_default();
            let unchanged = before.get("offenseKey") == after.get("offenseKey") && before.get("setBy") == after.get("setBy");
            if unchanged {
                sqlx::query("update cost_recovery.incident_offense set set_at = $2 where incident_id = $1")
                    .bind(incident_id)
                    .bind(
                        before
                            .get("setAt")
                            .and_then(Value::as_str)
                            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                            .map(|at| at.with_timezone(&Utc)),
                    )
                    .execute(&mut *tx)
                    .await?;
            } else if let Some(changes) = history::updated_changes(&before, &after) {
                record_offense(&mut *tx, actor, incident_id, history::UPDATED, changes).await?;
            }
        }
        None => {
            sqlx::query(
                r#"insert into cost_recovery.incident_offense (incident_id, offense_key, set_by, set_at)
                   values ($1, $2, $3, now())"#,
            )
            .bind(incident_id)
            .bind(&key)
            .bind(set_by)
            .execute(&mut *tx)
            .await?;
            let after = offense_fields(&mut *tx, incident_id).await?.unwrap_or_default();
            record_offense(&mut *tx, actor, incident_id, history::CREATED, history::created_changes(&after)).await?;
        }
    }
    Ok(())
}

/// Fields of the chosen offense in the shape of a history entry (the primary key `incidentId` never appears).
async fn offense_fields(conn: &mut PgConnection, incident_id: &str) -> ApiResult<Option<history::Fields>> {
    let row: Option<Value> =
        sqlx::query_scalar("select to_jsonb(t) from cost_recovery.incident_offense t where t.incident_id = $1")
            .bind(incident_id)
            .fetch_optional(conn)
            .await?;
    Ok(row.map(|row| history::fields_from_row(row, &[], &["incidentId"])))
}

async fn record_offense(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    incident_id: &str,
    action: &str,
    changes: Value,
) -> ApiResult<()> {
    history::record_history(
        conn,
        actor,
        HistoryEntry {
            entity: INCIDENT_OFFENSE,
            entity_id: incident_id.to_string(),
            parent: None,
            action,
            changes,
        },
    )
    .await
}

// ----- address book -----

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DebtorBody {
    name: String,
    #[serde(default)]
    street: String,
    #[serde(default)]
    postal_code: String,
    #[serde(default)]
    city: String,
    #[serde(default)]
    role: String,
    #[serde(default)]
    notes: String,
}

/// `AddressBookInput`: all trimmed, the name at least one character.
fn debtor_fields(body: Value) -> ApiResult<[String; 6]> {
    let input: DebtorBody = parse_body(body)?;
    let name = text("name", &input.name, usize::MAX)?;
    if name.is_empty() {
        return Err(invalid("name", "Too small: expected string to have >=1 characters"));
    }
    Ok([
        name,
        text("street", &input.street, usize::MAX)?,
        text("postalCode", &input.postal_code, usize::MAX)?,
        text("city", &input.city, usize::MAX)?,
        text("role", &input.role, usize::MAX)?,
        text("notes", &input.notes, usize::MAX)?,
    ])
}

async fn debtor_dto(conn: &mut PgConnection, id: Uuid) -> ApiResult<Value> {
    let row = sqlx::query(
        "select id, name, street, postal_code, city, role, notes, version from cost_recovery.address_book where id = $1",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?
    .ok_or_else(not_found)?;
    Ok(json!({
        "id": row.get::<Uuid, _>("id").to_string(),
        "name": row.get::<String, _>("name"),
        "street": row.get::<String, _>("street"),
        "postalCode": row.get::<String, _>("postal_code"),
        "city": row.get::<String, _>("city"),
        "role": row.get::<String, _>("role"),
        "notes": row.get::<String, _>("notes"),
        "version": row.get::<i32, _>("version"),
    }))
}

async fn create_debtor(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let [name, street, postal_code, city, role, notes] = debtor_fields(body)?;
    let actor = HistoryActor::from(&user);
    let id = Uuid::now_v7();
    let mut tx = auth.db.pool.begin().await?;
    sqlx::query(
        r#"insert into cost_recovery.address_book (id, name, street, postal_code, city, role, notes, version)
           values ($1, $2, $3, $4, $5, $6, $7, 1)"#,
    )
    .bind(id)
    .bind(name)
    .bind(street)
    .bind(postal_code)
    .bind(city)
    .bind(role)
    .bind(notes)
    .execute(&mut *tx)
    .await?;
    history::record_created(&mut tx, &actor, ADDRESS_BOOK, id, None, &[]).await?;
    let dto = debtor_dto(&mut tx, id).await?;
    tx.commit().await?;
    created(dto)
}

async fn update_debtor(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let [name, street, postal_code, city, role, notes] = debtor_fields(body)?;
    let id = notice_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let found: Option<Uuid> = sqlx::query_scalar("select id from cost_recovery.address_book where id = $1 for update")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    if found.is_none() {
        return Err(not_found());
    }
    let before = history::load_fields(&mut tx, ADDRESS_BOOK, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update cost_recovery.address_book
           set name = $2, street = $3, postal_code = $4, city = $5, role = $6, notes = $7 where id = $1"#,
    )
    .bind(id)
    .bind(name)
    .bind(street)
    .bind(postal_code)
    .bind(city)
    .bind(role)
    .bind(notes)
    .execute(&mut *tx)
    .await?;
    finish_update(&mut tx, &actor, ADDRESS_BOOK, id, &before).await?;
    let dto = debtor_dto(&mut tx, id).await?;
    tx.commit().await?;
    ok(dto)
}

async fn remove_debtor(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let id = notice_id(&id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let found: Option<Uuid> = sqlx::query_scalar("select id from cost_recovery.address_book where id = $1 for update")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    if found.is_none() {
        return Err(not_found());
    }
    sqlx::query("delete from cost_recovery.address_book where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    history::record_deleted(&mut tx, &actor, ADDRESS_BOOK, id, None).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
