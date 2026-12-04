//! Deadline provider for the weekly digest (Nest `TrainingData.deadlines`).

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::db::Db;
use forga_core::digest::{self, DeadlineInput, Text};
use sqlx::Row;
use uuid::Uuid;

const ATTENDANCE: &str = "training.attendance";
const CLOSE: &str = "training.close";

/// Registers training session deadlines with the digest registry.
pub fn register_digest() {
    digest::register_deadline_provider("training", "training.sessions", |db, as_of| async move {
        deadlines(db, as_of).await
    });
}

/// Exclusive end of the Berlin calendar day `as_of` (Nest `berlinDayEnd`).
fn berlin_day_end(as_of: &str) -> anyhow::Result<DateTime<Utc>> {
    let next = chrono::NaiveDate::parse_from_str(as_of, "%Y-%m-%d")?
        .succ_opt()
        .ok_or_else(|| anyhow::anyhow!("invalid as_of"))?;
    let local = next
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| anyhow::anyhow!("invalid as_of"))?
        .and_local_timezone(Berlin)
        .single()
        .ok_or_else(|| anyhow::anyhow!("ambiguous berlin midnight"))?;
    Ok(local.with_timezone(&Utc) - Duration::milliseconds(1))
}

async fn deadlines(db: Db, as_of: String) -> anyhow::Result<Vec<DeadlineInput>> {
    let end = berlin_day_end(&as_of)?;
    let rows = sqlx::query(
        r#"select id, title, starts_at, ends_at, status, department_ids
           from training.session
           where status in ('planned', 'held') and ends_at < $1"#,
    )
    .bind(end)
    .fetch_all(&db.pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let id: Uuid = r.get("id");
        let held = r.get::<String, _>("status") == "held";
        let ends_at: DateTime<Utc> = r.get("ends_at");
        let starts_at: DateTime<Utc> = r.get("starts_at");
        let days = if held { 14 } else { 2 };
        // Nest: `new Date(endsAt + days).toISOString().slice(0, 10)` (UTC calendar day).
        let due_on = (ends_at + Duration::days(days)).format("%Y-%m-%d").to_string();
        let title: String = r.get("title");
        let start_day = starts_at.format("%Y-%m-%d").to_string();
        let department_ids: Vec<String> = r.get("department_ids");
        out.push(DeadlineInput {
            id: format!("{}:{id}", if held { "close" } else { "attendance" }),
            kind: if held { "session-close" } else { "session-attendance" }.into(),
            title: if held {
                Text::new("Dienst abschließen", "Close session")
            } else {
                Text::new("Anwesenheit erfassen", "Record attendance")
            },
            subject_type: "training.session".into(),
            subject_id: id.to_string(),
            subject_label: format!("{title} ({start_day})"),
            due_on,
            lead_days: 14,
            department_ids,
            permissions: vec![if held { CLOSE } else { ATTENDANCE }.into()],
            person_ids: None,
            group: None,
            health: false,
            person_id: None,
            to: Some(format!("/training/sessions/{id}")),
            held: false,
        });
    }
    Ok(out)
}
