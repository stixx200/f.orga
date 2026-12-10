//! Cost-recovery HTTP routes (Phase 4 – notice/debtor reads; writes, letters and treasury export).

mod audit_references;
mod digest;
mod export;
mod handover;
mod incident_calc;
mod letters;
mod lists;
mod reads;
mod search;
mod settings;
mod third_party;
mod write;

pub mod calculation;
pub mod import_payments;

/// Registers cost-recovery deadlines with the weekly digest (Nest `OverdueNotices`).
pub fn register_digest() {
    digest::register_digest();
}

/// Registers `cost-recovery.debtors` with the third-party registry (L14).
pub fn register_third_party() {
    third_party::register_third_party();
}

/// Registers Nest `CostRecoveryLists` templates with the core list registry.
pub fn register_lists() {
    lists::register_lists();
}

/// Registers cost-recovery audit reference resolvers.
pub fn register_audit_references() {
    audit_references::register_audit_references();
}

/// Registers cost notices with the global search (Nest `SearchRegistry`).
pub fn register_search() {
    search::register_search();
}

/// Nest `ExportRegistry.register('cost-recovery', …)`.
pub fn register_export() {
    export::register_export();
}

/// Nest cost-recovery history permissions.
pub fn register_history() {
    forga_core::history_api::register_permission("cost_recovery.notice", "cost-recovery.read");
    forga_core::history_api::register_permission("cost_recovery.address_book", "cost-recovery.write");
    forga_core::history_api::register_permission("cost_recovery.incident_offense", "cost-recovery.read");
    forga_core::history_api::register_permission(forga_core::incident_assessment::ENTITY, "cost-recovery.read");
}

use axum::Router;
use chrono::Utc;
use forga_core::auth::AuthState;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use calculation::{paid_of, round2, total_of};

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .merge(reads::routes(auth.clone()))
        .merge(write::routes(auth.clone()))
        .merge(letters::routes(auth.clone()))
        .merge(handover::routes(auth))
}

/// Columns of a notice as `to_notice_dto` reads them.
pub(crate) const NOTICE_COLUMNS: &str = r#"id, number, incident_id, dispatch_number, alarm_keyword, alarmed_at, location,
    offense_key, debtors, positions, reasoning, remedy, cash_reference, status,
    submitted_at, submitted_by, submitted_by_id, last_edited_by, last_edited_by_id,
    issued_at, issued_by, due_on, handed_over_at, change_reported_at, objection, cancellation, paid_on,
    payments, reminders, guests_not_charged, amends_id, amends_number,
    amended_by_id, amended_by_number, version"#;

fn claim_of(status: &str, positions: &Value) -> f64 {
    if status == "cancelled" {
        0.0
    } else {
        total_of(positions)
    }
}

pub(crate) fn refund_due(status: &str, positions: &Value, payments: &Value) -> f64 {
    const SETTLED: &[&str] = &["issued", "handed-over", "objection", "paid", "cancelled"];
    if !SETTLED.contains(&status) {
        return 0.0;
    }
    round2((paid_of(payments) - claim_of(status, positions)).max(0.0))
}

pub(crate) fn current_due_on(due_on: Option<&str>, reminders: &Value) -> Option<String> {
    reminders
        .as_array()
        .and_then(|a| a.last())
        .and_then(|r| r.get("dueOn").and_then(|v| v.as_str()).map(str::to_string))
        .or_else(|| due_on.map(str::to_string))
}

pub(crate) fn is_overdue(
    status: &str,
    due_on: Option<&str>,
    reminders: &Value,
    positions: &Value,
    payments: &Value,
    today: &str,
) -> bool {
    let due = current_due_on(due_on, reminders);
    (status == "issued" || status == "handed-over")
        && due.as_ref().is_some_and(|d| d.as_str() < today)
        && round2(total_of(positions) - paid_of(payments)) > 0.0
}

fn iso(ts: Option<chrono::DateTime<Utc>>) -> Value {
    match ts {
        Some(t) => json!(t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        None => Value::Null,
    }
}

pub(crate) fn to_notice_dto(r: &sqlx::postgres::PgRow, today: &str) -> Value {
    let status: String = r.get("status");
    let positions: Value = r.get("positions");
    let payments: Value = r.get("payments");
    let reminders: Value = r.get("reminders");
    let due_on: Option<String> = r.get("due_on");
    let issued_at: Option<chrono::DateTime<Utc>> = r.get("issued_at");
    let total = total_of(&positions);
    let paid = paid_of(&payments);
    let balance = if status == "amended" {
        0.0
    } else {
        round2(claim_of(&status, &positions) - paid)
    };
    let amends_id: Option<String> = r.get("amends_id");
    let amended_by_id: Option<String> = r.get("amended_by_id");
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "number": r.get::<String, _>("number"),
        "incidentId": r.get::<String, _>("incident_id"),
        "dispatchNumber": r.get::<String, _>("dispatch_number"),
        "alarmKeyword": r.get::<String, _>("alarm_keyword"),
        "alarmedAt": r.get::<chrono::DateTime<Utc>, _>("alarmed_at").to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "location": r.get::<String, _>("location"),
        "offenseKey": r.get::<String, _>("offense_key"),
        "debtors": r.get::<Value, _>("debtors"),
        "positions": positions,
        "total": total,
        "reasoning": r.get::<String, _>("reasoning"),
        "remedy": r.get::<String, _>("remedy"),
        "cashReference": r.get::<String, _>("cash_reference"),
        "status": status,
        "submittedAt": iso(r.get("submitted_at")),
        "submittedBy": r.get::<Option<String>, _>("submitted_by"),
        "submittedById": r.get::<Option<String>, _>("submitted_by_id"),
        "lastEditedBy": r.get::<Option<String>, _>("last_edited_by"),
        "lastEditedById": r.get::<Option<String>, _>("last_edited_by_id"),
        "issuedAt": iso(issued_at),
        "issuedBy": r.get::<Option<String>, _>("issued_by"),
        "dueOn": due_on,
        "handedOverAt": iso(r.get("handed_over_at")),
        "hasPdf": issued_at.is_some(),
        "objection": r.get::<Option<Value>, _>("objection"),
        "cancellation": r.get::<Option<Value>, _>("cancellation"),
        "paidOn": r.get::<Option<String>, _>("paid_on"),
        "payments": payments,
        "paid": paid,
        "balance": balance,
        "refundDue": refund_due(
            &r.get::<String, _>("status"),
            &r.get::<Value, _>("positions"),
            &r.get::<Value, _>("payments"),
        ),
        "overdue": is_overdue(
            &r.get::<String, _>("status"),
            r.get::<Option<String>, _>("due_on").as_deref(),
            &r.get::<Value, _>("reminders"),
            &r.get::<Value, _>("positions"),
            &r.get::<Value, _>("payments"),
            today,
        ),
        "reminders": reminders,
        "guestsNotCharged": r.get::<i32, _>("guests_not_charged"),
        "amends": amends_id.map(|id| json!({
            "id": id,
            "number": r.get::<Option<String>, _>("amends_number").unwrap_or_default(),
        })),
        "amendedBy": amended_by_id.map(|id| json!({
            "id": id,
            "number": r.get::<Option<String>, _>("amended_by_number").unwrap_or_default(),
        })),
        "version": r.get::<i32, _>("version"),
    })
}
