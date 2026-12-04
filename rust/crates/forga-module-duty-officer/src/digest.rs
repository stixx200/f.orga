//! Deadline provider for missing EvD reports (Nest `EvdReports.deadlines`).

use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::db::Db;
use forga_core::digest::{self, DeadlineInput, Text};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

const MANAGE: &str = "duty-officer.reports.manage";
const UNIT: &str = "duty-officer";

/// Registers missing EvD-report deadlines with the digest registry.
pub fn register_digest() {
    digest::register_deadline_provider("duty-officer", "duty-officer.evd-reports", |db, _as_of| async move {
        deadlines(db).await
    });
}

fn berlin_date(ts: DateTime<Utc>) -> String {
    ts.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

async fn report_required(db: &Db) -> anyhow::Result<bool> {
    let active: Option<bool> = sqlx::query_scalar("select active from core.module where id = 'duty-officer'")
        .fetch_optional(&db.pool)
        .await?;
    if active == Some(false) {
        return Ok(false);
    }
    let settings = sqlx::query_scalar::<_, Value>("select value from core.setting where section = 'duty-officer.general'")
        .fetch_optional(&db.pool)
        .await?
        .unwrap_or(json!({}));
    Ok(settings.get("reportRequired").and_then(Value::as_bool).unwrap_or(true))
}

async fn deadlines(db: Db) -> anyhow::Result<Vec<DeadlineInput>> {
    if !report_required(&db).await? {
        return Ok(vec![]);
    }
    let expected: Vec<Uuid> = sqlx::query_scalar("select incident_id from duty_officer.expected_report")
        .fetch_all(&db.pool)
        .await?;
    if expected.is_empty() {
        return Ok(vec![]);
    }

    let with_report: Vec<Uuid> = sqlx::query_scalar(
        r#"select distinct incident_id from incidents.report
           where unit = $1 and incident_id = any($2)"#,
    )
    .bind(UNIT)
    .bind(&expected)
    .fetch_all(&db.pool)
    .await?;
    let with_report: std::collections::HashSet<Uuid> = with_report.into_iter().collect();

    let exempted: Vec<Uuid> = sqlx::query_scalar(
        r#"select incident_id from duty_officer.incident_exemption where incident_id = any($1)"#,
    )
    .bind(&expected)
    .fetch_all(&db.pool)
    .await?;
    let exempted: std::collections::HashSet<Uuid> = exempted.into_iter().collect();

    let missing: Vec<Uuid> = expected
        .into_iter()
        .filter(|id| !with_report.contains(id) && !exempted.contains(id))
        .collect();
    if missing.is_empty() {
        return Ok(vec![]);
    }

    let incidents = sqlx::query(
        r#"select id, dispatch_number, alarm_keyword, alarmed_at
           from incidents.incident where id = any($1)"#,
    )
    .bind(&missing)
    .fetch_all(&db.pool)
    .await?;

    Ok(incidents
        .into_iter()
        .map(|r| {
            let id: Uuid = r.get("id");
            let dispatch: String = r.get("dispatch_number");
            let keyword: String = r.get("alarm_keyword");
            let alarmed_at: DateTime<Utc> = r.get("alarmed_at");
            DeadlineInput {
                id: format!("report-missing:{id}"),
                kind: "evd-report-missing".into(),
                title: Text::new("EvD-Bericht fehlt", "Duty officer report missing"),
                subject_type: "incidents.incident".into(),
                subject_id: id.to_string(),
                subject_label: format!("{dispatch} {keyword}"),
                due_on: berlin_date(alarmed_at),
                lead_days: 0,
                department_ids: vec![],
                permissions: vec![MANAGE.into()],
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: Some(format!("/incidents/incidents/{id}")),
                held: false,
            }
        })
        .collect())
}
