//! Deadline provider for the weekly digest (Nest `OverdueNotices`).

use forga_core::db::Db;
use forga_core::digest::{self, DeadlineInput, Text};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;

use crate::{current_due_on, is_overdue, refund_due};

const WRITE: &str = "cost-recovery.write";
const REFUND: &str = "cost-recovery.refund";

/// Registers cost-recovery overdue/refund deadlines with the digest registry.
pub fn register_digest() {
    digest::register_deadline_provider("cost-recovery", "cost-recovery.notices", |db, as_of| async move {
        deadlines(db, as_of).await
    });
}

fn day_after(date: &str) -> Option<String> {
    let d = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    Some((d + chrono::Duration::days(1)).format("%Y-%m-%d").to_string())
}

fn euro(amount: f64) -> (String, String) {
    let cents = (amount * 100.0).round() as i64;
    let sign = if cents < 0 { "-" } else { "" };
    let abs = cents.unsigned_abs();
    let whole = abs / 100;
    let frac = abs % 100;
    let whole_de = format!("{whole}")
        .as_bytes()
        .rchunks(3)
        .rev()
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect::<Vec<_>>()
        .join(".");
    (
        format!("{sign}{whole_de},{frac:02} €"),
        format!("{sign}{}.{:02} €", whole, frac),
    )
}

fn notice_label(number: &str, debtors: &Value) -> String {
    let names = debtors
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|d| d.get("name").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("; ")
        })
        .unwrap_or_default();
    [number, names.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

async fn deadlines(db: Db, as_of: String) -> anyhow::Result<Vec<DeadlineInput>> {
    let pool = &db.pool;
    let rows = sqlx::query(
        r#"select id, number, status, due_on, debtors, positions, payments, reminders, cancellation
           from cost_recovery.notice
           where status in ('issued', 'handed-over', 'objection', 'paid', 'cancelled')"#,
    )
    .fetch_all(pool)
    .await?;

    let mut out = Vec::new();
    for r in &rows {
        let id: Uuid = r.get("id");
        let status: String = r.get("status");
        let number: String = r.get("number");
        let debtors: Value = r.get("debtors");
        let positions: Value = r.get("positions");
        let payments: Value = r.get("payments");
        let reminders: Value = r.get("reminders");
        let due_on: Option<String> = r.get("due_on");
        let label = notice_label(&number, &debtors);

        if is_overdue(
            &status,
            due_on.as_deref(),
            &reminders,
            &positions,
            &payments,
            &as_of,
        ) {
            let reminded = reminders.as_array().map(|a| !a.is_empty()).unwrap_or(false);
            let current = current_due_on(due_on.as_deref(), &reminders).unwrap_or_else(|| as_of.clone());
            let Some(due) = day_after(&current) else { continue };
            out.push(DeadlineInput {
                id: format!("notice-overdue:{id}"),
                kind: "cost-recovery-overdue".into(),
                title: if reminded {
                    Text::new(
                        "Kostenbescheid trotz Zahlungserinnerung offen",
                        "Cost notice still open after reminder",
                    )
                } else {
                    Text::new(
                        "Kostenbescheid überfällig: Zahlungserinnerung",
                        "Cost notice overdue: payment reminder",
                    )
                },
                subject_type: "cost-recovery.notice".into(),
                subject_id: id.to_string(),
                subject_label: label.clone(),
                due_on: due,
                lead_days: 0,
                department_ids: vec![],
                permissions: vec![WRITE.into()],
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: Some(format!("/cost-recovery/notices/{id}")),
                held: false,
            });
        }

        let refund = refund_due(&status, &positions, &payments);
        if refund > 0.0 {
            let mut dates: Vec<String> = payments
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| p.get("reversal").and_then(Value::as_bool) != Some(true))
                .filter_map(|p| p.get("date").and_then(Value::as_str).map(str::to_string))
                .collect();
            if let Some(cancellation) = r.get::<Option<Value>, _>("cancellation") {
                if let Some(date) = cancellation.get("date").and_then(Value::as_str) {
                    dates.push(date.to_string());
                }
            }
            dates.sort();
            let since = dates.last().cloned().unwrap_or_else(|| as_of.clone());
            let (de_euro, en_euro) = euro(refund);
            out.push(DeadlineInput {
                id: format!("notice-refund:{id}"),
                kind: "cost-recovery-refund".into(),
                title: Text::new(
                    format!("Erstattung: {de_euro} zu viel gezahlt"),
                    format!("Refund: {en_euro} overpaid"),
                ),
                subject_type: "cost-recovery.notice".into(),
                subject_id: id.to_string(),
                subject_label: label,
                due_on: since,
                lead_days: 0,
                department_ids: vec![],
                permissions: vec![REFUND.into()],
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: Some(format!("/cost-recovery/notices/{id}")),
                held: false,
            });
        }
    }
    Ok(out)
}
