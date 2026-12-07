//! Deadline provider for the weekly digest (Nest `BackupOverviewService.deadlines`).

use chrono::Utc;
use forga_core::db::Db;
use forga_core::digest::{self, DeadlineInput, Text};
use sqlx::Row;

use crate::write::{backup_root, load_settings, settings_saved};
use crate::BACKUP_MANAGE;

/// Registers backup overview deadlines (`failed` / `stale`) with the digest registry.
pub fn register_digest() {
    digest::register_deadline_provider("backup", "backup.overview", |db, as_of| async move {
        deadlines(db, as_of).await
    });
}

async fn deadlines(db: Db, as_of: String) -> anyhow::Result<Vec<DeadlineInput>> {
    if backup_root().is_none() {
        return Ok(vec![]);
    }
    if !settings_saved(&db.pool).await.map_err(|e| anyhow::anyhow!("{}", e.body.code))? {
        return Ok(vec![]);
    }
    let loaded = load_settings(&db.pool).await.map_err(|e| anyhow::anyhow!("{}", e.body.code))?;
    let mut out = Vec::new();

    let on_failure = loaded.settings["notify"]["onFailure"].as_bool().unwrap_or(true);
    if on_failure {
        let latest = sqlx::query(
            r#"select id, error_code, status from backup.run
               where trigger in ('scheduled', 'manual') and status <> 'running'
               order by started_at desc limit 1"#,
        )
        .fetch_optional(&db.pool)
        .await?;
        if let Some(row) = latest {
            let status: String = row.get("status");
            if status == "failed" {
                let id: uuid::Uuid = row.get("id");
                let code: Option<String> = row.get("error_code");
                out.push(DeadlineInput {
                    id: format!("failed:{id}"),
                    kind: "failed".into(),
                    title: Text::new("Datensicherung fehlgeschlagen", "Backup failed"),
                    subject_type: "backup".into(),
                    subject_id: id.to_string(),
                    subject_label: code.unwrap_or_else(|| "backup.failed".into()),
                    due_on: as_of.clone(),
                    lead_days: 0,
                    department_ids: vec![],
                    permissions: vec![BACKUP_MANAGE.into()],
                    person_ids: None,
                    group: None,
                    health: false,
                    person_id: None,
                    to: Some("/backup".into()),
                    held: false,
                });
            }
        }
    }

    let mode = loaded.schedule_mode();
    let stale_hours = loaded.settings["notify"]["staleHours"].as_i64().unwrap_or(36);
    if mode != "off" {
        let success = sqlx::query(
            r#"select started_at from backup.run
               where status in ('ok', 'missing') and trigger in ('scheduled', 'manual', 'safety')
               order by started_at desc limit 1"#,
        )
        .fetch_optional(&db.pool)
        .await?;
        let (stale, label) = match &success {
            None => (true, "–".into()),
            Some(row) => {
                let started: chrono::DateTime<Utc> = row.get("started_at");
                (
                    Utc::now() - started > chrono::TimeDelta::hours(stale_hours),
                    started.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                )
            }
        };
        if stale {
            out.push(DeadlineInput {
                id: "stale".into(),
                kind: "stale".into(),
                title: Text::new("Keine aktuelle Datensicherung", "No recent backup"),
                subject_type: "backup".into(),
                subject_id: "stale".into(),
                subject_label: label,
                due_on: as_of,
                lead_days: 0,
                department_ids: vec![],
                permissions: vec![BACKUP_MANAGE.into()],
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: Some("/backup".into()),
                held: false,
            });
        }
    }
    Ok(out)
}
