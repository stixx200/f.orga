//! Deadline provider for the weekly digest (Nest `CompensationData.deadlines`).

use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::db::Db;
use forga_core::digest::{self, DeadlineInput, Text};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;

const RUNS: &str = "compensation.runs";

/// Registers compensation deadlines with the digest registry.
pub fn register_digest() {
    digest::register_deadline_provider("compensation", "compensation.runs", |db, _as_of| async move {
        deadlines(db).await
    });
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
        format!("{sign}{whole_de},{frac:02}\u{a0}€"),
        format!("{sign}{}.{:02} €", whole, frac),
    )
}

fn berlin_date(ts: DateTime<Utc>) -> String {
    ts.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

async fn deadlines(db: Db) -> anyhow::Result<Vec<DeadlineInput>> {
    let pool = &db.pool;
    let mut out = Vec::new();

    let runs = sqlx::query(
        r#"select id, number, closed_at, manual_payouts from compensation.run where status <> 'draft'"#,
    )
    .fetch_all(pool)
    .await?;
    for r in &runs {
        let run_id: Uuid = r.get("id");
        let number: String = r.get("number");
        let closed_at: Option<DateTime<Utc>> = r.get("closed_at");
        let due_on = berlin_date(closed_at.unwrap_or_else(Utc::now));
        let manuals: Value = r.get("manual_payouts");
        let Some(arr) = manuals.as_array() else { continue };
        for p in arr {
            if p.get("paidAt").and_then(Value::as_str).is_some() {
                continue;
            }
            let key = p.get("key").and_then(Value::as_str).unwrap_or("");
            let name = p.get("name").and_then(Value::as_str).unwrap_or("");
            let amount = p.get("amount").and_then(Value::as_f64).unwrap_or(0.0);
            let (de_euro, en_euro) = euro(amount);
            out.push(DeadlineInput {
                id: format!("manual-payout:{run_id}:{key}"),
                kind: "compensation-manual-payout".into(),
                title: Text::new(
                    format!("Ohne Bankverbindung auszahlen: {de_euro}"),
                    format!("Pay out without bank account: {en_euro}"),
                ),
                subject_type: "compensation.run".into(),
                subject_id: run_id.to_string(),
                subject_label: format!("{number} · {name}"),
                due_on: due_on.clone(),
                lead_days: 0,
                department_ids: vec![],
                permissions: vec![RUNS.into()],
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: Some(format!("/compensation/runs/{run_id}")),
                held: false,
            });
        }
    }

    let open = sqlx::query(
        r#"select i.id, i.person_id, i.label, i.date
           from compensation.item i
           left join compensation.run r on r.id = i.run_id
           where i.kind = 'loss-of-earnings' and i.amount is null
             and (i.run_id is null or r.status = 'draft')"#,
    )
    .fetch_all(pool)
    .await?;
    for r in open {
        let id: Uuid = r.get("id");
        let person_id: String = r.get("person_id");
        out.push(DeadlineInput {
            id: format!("loss-of-earnings:{id}"),
            kind: "compensation-amount-missing".into(),
            title: Text::new("Verdienstausfall: Betrag eintragen", "Loss of earnings: enter amount"),
            subject_type: "compensation.item".into(),
            subject_id: id.to_string(),
            subject_label: r.get("label"),
            due_on: r.get("date"),
            lead_days: 0,
            department_ids: vec![],
            permissions: vec![RUNS.into()],
            person_ids: None,
            group: None,
            health: false,
            person_id: Some(person_id),
            to: None,
            held: false,
        });
    }

    Ok(out)
}
