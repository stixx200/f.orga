//! Payments import of the treasury (`cost-recovery.payments`) – Nest `PaymentsImport.run`.
//!
//! Payments are matched by file number or cash reference. A cash reference only matches notices in effect
//! (issued, handed over, objection, paid). Partial payments are recorded with the remaining balance, overpayments
//! are reported. Duplicates are counted against the payments recorded before the import; preview and import count
//! the same way, since the preview also adds the rows in memory (without saving).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::history::{self, HistoryActor};
use forga_core::import_normalize::parse_date;
use forga_core::import_run::{
    ImportProfileRunner, ImportRow, ImportRunError, ImportRunFuture, ImportRunInput, ImportRunResult,
    SharedRunner,
};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::calculation::{is_active_payment, paid_of, parse_amount, round2, total_of, OPEN_STATUSES};
use crate::write::audit;

const NOTICE: &str = "cost_recovery.notice";

pub fn runner() -> SharedRunner {
    Arc::new(PaymentsRunner)
}

struct PaymentsRunner;

impl ImportProfileRunner for PaymentsRunner {
    fn run<'a>(
        &'a self,
        pool: &'a PgPool,
        rows: Vec<ImportRow>,
        input: ImportRunInput,
    ) -> ImportRunFuture<'a> {
        Box::pin(async move { run_payments(pool, rows, input).await })
    }
}

fn internal<E: std::fmt::Debug>(error: E) -> ImportRunError {
    tracing::error!(?error, "import step failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal")
}

/// One notice as loaded (and modified in memory, also in the preview).
struct Notice {
    id: Uuid,
    number: String,
    status: String,
    issued_at: Option<DateTime<Utc>>,
    paid_on: Option<String>,
    positions: Value,
    payments: Vec<Value>,
    objection_pending: bool,
    dirty: bool,
}

impl Notice {
    fn payments_json(&self) -> Value {
        Value::Array(self.payments.clone())
    }
}

fn berlin_date(ts: DateTime<Utc>) -> String {
    ts.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

fn payment_key(notice_id: Uuid, date: &str, amount: f64) -> String {
    format!("{notice_id}|{date}|{amount:.2}")
}

fn money(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

async fn load_notice(pool: &PgPool, id: Uuid) -> Result<Notice, ImportRunError> {
    let r = sqlx::query(
        r#"select id, number, status, issued_at, paid_on, positions, payments, objection
           from cost_recovery.notice where id = $1"#,
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .map_err(internal)?;
    let payments: Value = r.get("payments");
    let objection: Option<Value> = r.get("objection");
    Ok(Notice {
        id: r.get("id"),
        number: r.get("number"),
        status: r.get("status"),
        issued_at: r.get("issued_at"),
        paid_on: r.get("paid_on"),
        positions: r.get("positions"),
        payments: payments.as_array().cloned().unwrap_or_default(),
        objection_pending: objection
            .as_ref()
            .and_then(|o| o.get("result"))
            .and_then(Value::as_str)
            == Some("pending"),
        dirty: false,
    })
}

async fn candidate_ids(
    pool: &PgPool,
    number: &str,
    cash_reference: &str,
) -> Result<Vec<Uuid>, ImportRunError> {
    if !number.is_empty() {
        sqlx::query_scalar(r#"select id from cost_recovery.notice where number = $1"#)
            .bind(number)
            .fetch_all(pool)
            .await
            .map_err(internal)
    } else if !cash_reference.is_empty() {
        let mut statuses: Vec<String> = OPEN_STATUSES.iter().map(|s| s.to_string()).collect();
        statuses.push("paid".into());
        sqlx::query_scalar(
            r#"select id from cost_recovery.notice where cash_reference = $1 and status = any($2)"#,
        )
        .bind(cash_reference)
        .bind(statuses)
        .fetch_all(pool)
        .await
        .map_err(internal)
    } else {
        Ok(vec![])
    }
}

async fn run_payments(
    pool: &PgPool,
    rows: Vec<ImportRow>,
    input: ImportRunInput,
) -> Result<ImportRunResult, ImportRunError> {
    let today = berlin_date(Utc::now());
    let mut notices: HashMap<Uuid, Notice> = HashMap::new();
    // Payments per notice, date and amount recorded before this import, and how often each occurred in the file so far.
    let mut before: HashMap<String, usize> = HashMap::new();
    let mut known: HashSet<Uuid> = HashSet::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut results: Vec<Value> = Vec::new();

    for ImportRow { row, values } in rows {
        let number = values.get("number").map(|v| v.trim()).unwrap_or("").to_string();
        let cash_reference = values
            .get("cashReference")
            .map(|v| v.trim())
            .unwrap_or("")
            .to_string();
        let label = if !number.is_empty() {
            number.clone()
        } else {
            cash_reference.clone()
        };
        let error = |code: &str, params: Value| {
            json!({ "row": row, "action": "error", "label": label, "messages": [{ "code": code, "params": params }] })
        };

        let ids = candidate_ids(pool, &number, &cash_reference).await?;
        if ids.is_empty() {
            results.push(error("cost-recovery.import.unknownNotice", json!({ "reference": label })));
            continue;
        }
        if ids.len() > 1 {
            let mut numbers = Vec::new();
            for id in &ids {
                if !notices.contains_key(id) {
                    notices.insert(*id, load_notice(pool, *id).await?);
                }
                numbers.push(notices[id].number.clone());
            }
            results.push(error(
                "cost-recovery.import.ambiguous",
                json!({ "reference": label, "numbers": numbers.join(", ") }),
            ));
            continue;
        }
        let id = ids[0];
        if !notices.contains_key(&id) {
            notices.insert(id, load_notice(pool, id).await?);
        }
        let notice = notices.get_mut(&id).expect("notice loaded");
        if known.insert(id) {
            for p in notice.payments.iter().filter(|p| is_active_payment(p)) {
                let date = p.get("date").and_then(Value::as_str).unwrap_or("");
                let amount = p.get("amount").and_then(Value::as_f64).unwrap_or(0.0);
                *before.entry(payment_key(id, date, amount)).or_insert(0) += 1;
            }
        }

        let Some(paid_on) = parse_date(values.get("paidOn").map(String::as_str).unwrap_or("")) else {
            results.push(error("imports.invalidDate", json!({})));
            continue;
        };
        if notice.status != "paid" && !OPEN_STATUSES.contains(&notice.status.as_str()) {
            results.push(error(
                "cost-recovery.import.notOpen",
                json!({ "reference": label, "status": notice.status }),
            ));
            continue;
        }
        if let Some(issued) = notice.issued_at {
            if paid_on < berlin_date(issued) {
                results.push(error("cost-recovery.paymentBeforeIssue", json!({})));
                continue;
            }
        }
        if paid_on > today {
            results.push(error("cost-recovery.paymentInFuture", json!({})));
            continue;
        }

        let total = total_of(&notice.positions);
        let open = round2(total - paid_of(&notice.payments_json()));
        let mut amount = open;
        if let Some(raw) = values.get("amount").filter(|v| !v.is_empty()) {
            match parse_amount(raw) {
                Some(parsed) if parsed > 0.0 => amount = parsed,
                _ => {
                    results.push(error("cost-recovery.import.invalidAmount", json!({ "value": raw })));
                    continue;
                }
            }
        }
        // A paid notice without amount stays as it is.
        if amount <= 0.0 {
            results.push(json!({ "row": row, "action": "unchanged", "label": label, "messages": [] }));
            continue;
        }

        let key = payment_key(id, &paid_on, amount);
        let occurrence = seen.get(&key).copied().unwrap_or(0) + 1;
        seen.insert(key.clone(), occurrence);
        let params = json!({
            "reference": notice.number,
            "amount": format!("{amount:.2}"),
            "total": format!("{total:.2}"),
            "open": format!("{:.2}", round2(open - amount)),
            "date": paid_on,
        });
        // Imported again: a payment recorded before the import is not booked twice.
        if occurrence <= before.get(&key).copied().unwrap_or(0) {
            results.push(json!({
                "row": row, "action": "unchanged", "label": label,
                "messages": [{ "code": "cost-recovery.import.alreadyRecorded", "params": params }],
            }));
            continue;
        }

        let mut messages: Vec<Value> = Vec::new();
        if occurrence > 1 {
            messages.push(json!({ "code": "cost-recovery.import.repeated", "params": params }));
        }
        if amount < open {
            messages.push(json!({ "code": "cost-recovery.import.partialPayment", "params": params }));
        }
        if amount > open {
            let mut over = params.clone();
            over["open"] = json!(format!("{:.2}", round2(amount - open)));
            messages.push(json!({ "code": "cost-recovery.import.overpayment", "params": over }));
        }

        // Also in the preview (not saved), so later rows of the same notice see the open amount after this one.
        notice.payments.push(json!({
            "id": Uuid::now_v7().to_string(),
            "date": paid_on,
            "amount": money(amount),
            "note": "Import Kämmerei",
            "recordedBy": input.user_display_name(),
            "reversal": null,
        }));
        notice.dirty = true;
        if paid_of(&notice.payments_json()) >= total && !notice.objection_pending {
            notice.status = "paid".into();
            notice.paid_on = notice
                .payments
                .iter()
                .filter(|p| {
                    is_active_payment(p) && p.get("amount").and_then(Value::as_f64).unwrap_or(0.0) > 0.0
                })
                .filter_map(|p| p.get("date").and_then(Value::as_str).map(str::to_string))
                .max();
        }
        results.push(json!({ "row": row, "action": "update", "label": label, "messages": messages }));
    }

    if !input.dry_run {
        // Nest `PaymentsImport.run`: HistorySubscriber on flush + `cost-recovery.payments-imported`.
        let actor = HistoryActor::from(&input.user);
        let mut tx = pool.begin().await.map_err(internal)?;
        for notice in notices.values().filter(|n| n.dirty) {
            let before = history::load_fields(&mut *tx, NOTICE, notice.id, &[], &[])
                .await
                .map_err(internal)?
                .unwrap_or_default();
            sqlx::query(
                r#"update cost_recovery.notice
                   set payments = $2, status = $3, paid_on = $4
                   where id = $1"#,
            )
            .bind(notice.id)
            .bind(notice.payments_json())
            .bind(&notice.status)
            .bind(&notice.paid_on)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            if history::record_updated(&mut *tx, &actor, NOTICE, notice.id, None, &before, &[])
                .await
                .map_err(internal)?
            {
                history::bump_version(&mut *tx, NOTICE, notice.id)
                    .await
                    .map_err(internal)?;
            }
        }
        tx.commit().await.map_err(internal)?;
        let booked = results
            .iter()
            .filter(|r| r.get("action").and_then(Value::as_str) == Some("update"))
            .count();
        audit(
            pool,
            &input.user,
            "cost-recovery.payments-imported",
            json!({ "booked": booked }),
        )
        .await
        .map_err(internal)?;
    }

    Ok(ImportRunResult::from_row_actions(input.dry_run, results))
}
