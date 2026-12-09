//! Core deadline providers for the weekly digest (Nest `TokenDeadlines`, `DomainEvents.failures`).

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Europe::Berlin;
use sqlx::Row;
use uuid::Uuid;

use crate::db::Db;
use crate::digest::{self, DeadlineInput, Text};

/// Nest `API_TOKEN_REMINDER_DAYS` (`@forga/core-contracts`).
const API_TOKEN_REMINDER_DAYS: i64 = 30;
const TOKENS_MANAGE: &str = "core.tokens.manage";
const AUDIT_READ: &str = "core.audit.read";
const FAILED_ACTION: &str = "events.handler-failed";

/// Registers core digest deadlines (API-token expiry + failed domain-event handlers).
pub fn register_digest() {
    digest::register_deadline_provider("core", "core.api-tokens", |db, as_of| async move {
        token_deadlines(db, as_of).await
    });
    digest::register_deadline_provider("core", "core.event-failures", |db, _as_of| async move {
        event_failure_deadlines(db).await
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

fn berlin_date(at: DateTime<Utc>) -> String {
    at.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

/// Nest `TokenDeadlines.due`: active tokens (not revoked; still valid at end of `as_of`, or without expiry).
async fn token_deadlines(db: Db, as_of: String) -> anyhow::Result<Vec<DeadlineInput>> {
    let end = berlin_day_end(&as_of)?;
    let rows = sqlx::query(
        r#"select id, name, expires_at
           from core.api_token
           where revoked_at is null and kind = 'service'
             and (expires_at is null or expires_at >= $1)"#,
    )
    .bind(end)
    .fetch_all(&db.pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| {
            let id: Uuid = r.get("id");
            let name: String = r.get("name");
            let expires_at: Option<DateTime<Utc>> = r.get("expires_at");
            let (title_de, title_en, due_on) = match expires_at {
                Some(at) => (
                    format!("API-Token „{name}“ läuft ab – neu ausstellen oder auslaufen lassen"),
                    format!("API token \"{name}\" expires – issue a new one or let it end"),
                    berlin_date(at),
                ),
                None => (
                    format!("API-Token „{name}“ ohne Ablauf – neu mit Ablaufdatum ausstellen"),
                    format!("API token \"{name}\" without expiry – issue it again with an expiry date"),
                    as_of.clone(),
                ),
            };
            DeadlineInput {
                id: format!("api-token-expiry:{id}"),
                kind: "api-token-expiry".into(),
                title: Text::new(title_de, title_en),
                subject_type: "core.api-token".into(),
                subject_id: id.to_string(),
                subject_label: name,
                due_on,
                lead_days: API_TOKEN_REMINDER_DAYS,
                department_ids: vec![],
                permissions: vec![TOKENS_MANAGE.into()],
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                // Nest TokenDeadlines: task names only the token; holding the permission (incl. step-up) suffices.
                to: Some("/admin/tokens".into()),
                held: true,
            }
        })
        .collect())
}

/// Nest `DomainEvents.failures`: failed handlers of the last 30 days for `core.audit.read`.
async fn event_failure_deadlines(db: Db) -> anyhow::Result<Vec<DeadlineInput>> {
    let since = Utc::now() - Duration::days(30);
    let rows = sqlx::query(
        r#"select id, "timestamp", details
           from core.audit
           where action = $1 and "timestamp" >= $2
           order by "timestamp" desc
           limit 50"#,
    )
    .bind(FAILED_ACTION)
    .bind(since)
    .fetch_all(&db.pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| {
            let id: Uuid = r.get("id");
            let timestamp: DateTime<Utc> = r.get("timestamp");
            let details: serde_json::Value = r.get("details");
            let event = details
                .get("event")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            // Nest uses `timestamp.toISOString().slice(0, 10)` (UTC calendar day).
            let due_on = timestamp.format("%Y-%m-%d").to_string();
            DeadlineInput {
                id: format!("event-failed:{id}"),
                kind: "event-handler-failed".into(),
                title: Text::new(
                    "Verarbeitung zwischen Modulen fehlgeschlagen",
                    "Processing between modules failed",
                ),
                subject_type: "core.audit".into(),
                subject_id: id.to_string(),
                subject_label: event,
                due_on,
                lead_days: 0,
                department_ids: vec![],
                permissions: vec![AUDIT_READ.into()],
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: Some("/admin/audit?action=events.".into()),
                held: false,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn berlin_day_end_is_last_ms_of_the_day() {
        // Winter: Europe/Berlin = UTC+1 → end of 2026-01-15 is 2026-01-15T22:59:59.999Z.
        let end = berlin_day_end("2026-01-15").expect("ok");
        assert_eq!(end.to_rfc3339_opts(chrono::SecondsFormat::Millis, true), "2026-01-15T22:59:59.999Z");
    }
}
