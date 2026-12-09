//! Deadline provider for the weekly digest (Nest `IncidentsDeadlines`).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::auth::AuthState;
use forga_core::config::Config;
use forga_core::db::Db;
use forga_core::digest::{self, DeadlineInput, Text};
use serde_json::{json, Value};
use sqlx::Row;
use std::sync::Arc;
use uuid::Uuid;

use crate::access::{RELEASE, REVIEW, WRITE};
use crate::units::{get_unit, UNITS};

/// Registers incident-report workflow deadlines with the digest registry.
pub fn register_digest() {
    digest::register_deadline_provider("incidents", "incidents.reports", |db, as_of| async move {
        deadlines(db, as_of).await
    });
}

fn berlin_date(ts: DateTime<Utc>) -> String {
    ts.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

async fn writer_index(db: &Db) -> anyhow::Result<(HashMap<String, HashSet<String>>, HashMap<String, HashSet<String>>)> {
    let auth = AuthState {
        db: db.clone(),
        config: Arc::new(Config {
            database_url: String::new(),
            stage: "digest".into(),
            public_url: None,
            trust_proxy: None,
            secure_cookies: false,
            secret_key: None,
            setup_token: None,
            listen: String::new(),
            rust_modules: HashSet::new(),
            login_lock: false,
        }),
    };
    let users = sqlx::query(
        r#"select id, person_id from core."user" where active = true and person_id is not null"#,
    )
    .fetch_all(&db.pool)
    .await?;

    let mut by_department: HashMap<String, HashSet<String>> = HashMap::new();
    let mut by_unit: HashMap<String, HashSet<String>> = HashMap::new();
    // Collect department ids we may need from reports later; build lazily per grant.
    for u in users {
        let user_id: Uuid = u.get("id");
        let person_id: String = u.get("person_id");
        let grants = auth.held_permissions(user_id).await.map_err(|e| anyhow::anyhow!("{}", e.body.code))?;
        let releaser = matches!(grants.get(RELEASE), Some(Value::String(s)) if s == "brigade");
        if releaser {
            // Releasers write every department and unit; mark with a sentinel filled when queried.
            by_department.entry("*".into()).or_default().insert(person_id.clone());
            by_unit.entry("*".into()).or_default().insert(person_id.clone());
        }
        if let Some(grant) = grants.get(WRITE) {
            match grant {
                Value::String(s) if s == "brigade" => {
                    by_department.entry("*".into()).or_default().insert(person_id.clone());
                }
                Value::Array(items) => {
                    for d in items.iter().filter_map(Value::as_str) {
                        by_department.entry(d.to_string()).or_default().insert(person_id.clone());
                    }
                }
                _ => {}
            }
        }
        for unit in UNITS {
            if matches!(grants.get(unit.write_permission), Some(Value::String(s)) if s == "brigade") {
                by_unit.entry(unit.key.to_string()).or_default().insert(person_id.clone());
            }
        }
    }
    Ok((by_department, by_unit))
}

fn writers_of(index: &HashMap<String, HashSet<String>>, key: &str) -> HashSet<String> {
    let mut set = index.get(key).cloned().unwrap_or_default();
    if let Some(all) = index.get("*") {
        set.extend(all.iter().cloned());
    }
    set
}

async fn deadlines(db: Db, as_of: String) -> anyhow::Result<Vec<DeadlineInput>> {
    let pool = &db.pool;
    let settings = sqlx::query_scalar::<_, Value>("select value from core.setting where section = 'incidents.general'")
        .fetch_optional(pool)
        .await?
        .unwrap_or(json!({}));
    let external_leading = settings.get("externalLeading").and_then(Value::as_str).unwrap_or("");

    let statuses = vec!["draft", "review", "released-compensation"];

    let rows = if external_leading == "mp-feuer" {
        sqlx::query(
            r#"select r.id, r.department_id, r.unit, r.number, r.status, r.locked, r.return_comment,
                      r.author_person_id, r.alarmed_at, r.managed_by,
                      i.dispatch_number, i.alarm_keyword, i.id as incident_id,
                      (i.billing_released_at is null and not exists (
                          select 1 from incidents.report x where x.incident_id = i.id and x.status <> 'released-compensation'
                      )) as billing_open
               from incidents.report r
               join incidents.incident i on i.id = r.incident_id
               where r.status = any($1)
                 and (r.managed_by is null or r.managed_by <> 'mp-feuer')"#,
        )
        .bind(&statuses)
        .fetch_all(pool)
        .await?
    } else {
        sqlx::query(
            r#"select r.id, r.department_id, r.unit, r.number, r.status, r.locked, r.return_comment,
                      r.author_person_id, r.alarmed_at, r.managed_by,
                      i.dispatch_number, i.alarm_keyword, i.id as incident_id,
                      (i.billing_released_at is null and not exists (
                          select 1 from incidents.report x where x.incident_id = i.id and x.status <> 'released-compensation'
                      )) as billing_open
               from incidents.report r
               join incidents.incident i on i.id = r.incident_id
               where r.status = any($1)"#,
        )
        .bind(&statuses)
        .fetch_all(pool)
        .await?
    };

    let (by_department, by_unit) = writer_index(&db).await?;
    let mut out = Vec::with_capacity(rows.len());
    let mut billing_seen: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
    for r in rows {
        let id: Uuid = r.get("id");
        let status: String = r.get("status");
        let number: String = r.get("number");
        let dispatch: String = r.get("dispatch_number");
        let keyword: String = r.get("alarm_keyword");
        let label = format!("{dispatch} {keyword} ({number})");
        let alarmed_at: DateTime<Utc> = r.get("alarmed_at");
        let due = |days: i64| berlin_date(alarmed_at + Duration::days(days));
        let department_id: Option<String> = r.get("department_id");
        let unit_key: Option<String> = r.get("unit");
        let unit = if department_id.is_none() {
            get_unit(unit_key.as_deref())
        } else {
            None
        };
        let department_ids = department_id.clone().into_iter().collect::<Vec<_>>();
        let write = unit.map(|u| u.write_permission).unwrap_or(WRITE);
        let review = unit.map(|u| u.review_permission).unwrap_or(REVIEW);

        if status == "released-compensation" {
            // One entry per incident: all its reports are released, the release of the incident is open.
            let incident_id: Uuid = r.get("incident_id");
            if !r.get::<bool, _>("billing_open") || !billing_seen.insert(incident_id) {
                continue;
            }
            out.push(DeadlineInput {
                id: format!("incident-billing:{incident_id}"),
                kind: "incident-billing".into(),
                title: Text::new(
                    "Einsatz freigeben",
                    "Release incident",
                ),
                subject_type: "incidents.incident".into(),
                subject_id: incident_id.to_string(),
                subject_label: format!("{dispatch} {keyword}"),
                due_on: due(42),
                lead_days: 28,
                department_ids: vec![],
                permissions: vec![RELEASE.into()],
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: None,
                held: false,
            });
            continue;
        }

        if status == "review" {
            out.push(DeadlineInput {
                id: format!("report-review:{id}"),
                kind: "report-review".into(),
                title: Text::new(
                    "Einsatzbericht prüfen und freigeben",
                    "Review and release incident report",
                ),
                subject_type: "incidents.report".into(),
                subject_id: id.to_string(),
                subject_label: label,
                due_on: due(14),
                lead_days: 14,
                department_ids: department_ids.clone(),
                permissions: vec![RELEASE.into(), review.into()],
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: None,
                held: false,
            });
            continue;
        }

        let locked: bool = r.get("locked");
        if locked {
            out.push(DeadlineInput {
                id: format!("report-locked:{id}"),
                kind: "report-locked".into(),
                title: Text::new(
                    "Gesperrten Entwurf fertigstellen oder entsperren",
                    "Complete or unlock locked draft",
                ),
                subject_type: "incidents.report".into(),
                subject_id: id.to_string(),
                subject_label: label,
                due_on: due(7),
                lead_days: 7,
                department_ids: vec![],
                permissions: vec![RELEASE.into()],
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: None,
                held: false,
            });
            continue;
        }

        let department_perms = if unit.is_some() {
            vec![review.to_string(), RELEASE.to_string()]
        } else {
            vec![WRITE.to_string(), RELEASE.to_string()]
        };
        let possible = match &department_id {
            Some(d) => writers_of(&by_department, d),
            None => writers_of(&by_unit, unit_key.as_deref().unwrap_or("")),
        };
        let author: Option<String> = r.get("author_person_id");
        if author.as_ref().map_or(true, |a| !possible.contains(a)) {
            out.push(DeadlineInput {
                id: format!("report-open:{id}"),
                kind: "report-no-author".into(),
                title: Text::new(
                    "Verfasser für Einsatzbericht zuweisen",
                    "Assign author of incident report",
                ),
                subject_type: "incidents.report".into(),
                subject_id: id.to_string(),
                subject_label: label,
                due_on: due(7),
                lead_days: 7,
                department_ids: department_ids.clone(),
                permissions: department_perms,
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: None,
                held: false,
            });
            continue;
        }

        let due_seven = due(7);
        if due_seven.as_str() < as_of.as_str() {
            out.push(DeadlineInput {
                id: format!("report-open:{id}"),
                kind: "report-overdue".into(),
                title: Text::new(
                    "Überfälligen Einsatzbericht fertigstellen lassen",
                    "Have overdue incident report completed",
                ),
                subject_type: "incidents.report".into(),
                subject_id: id.to_string(),
                subject_label: label,
                due_on: due_seven,
                lead_days: 7,
                department_ids: department_ids.clone(),
                permissions: department_perms,
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: None,
                held: false,
            });
            continue;
        }

        let returned = r.get::<Option<String>, _>("return_comment").is_some();
        out.push(DeadlineInput {
            id: format!("report-open:{id}"),
            kind: if returned { "report-returned" } else { "report-open" }.into(),
            title: if returned {
                Text::new("Einsatzbericht überarbeiten", "Revise incident report")
            } else {
                Text::new("Einsatzbericht schreiben", "Write incident report")
            },
            subject_type: "incidents.report".into(),
            subject_id: id.to_string(),
            subject_label: label,
            due_on: due_seven,
            lead_days: 7,
            department_ids,
            permissions: vec![write.into()],
            person_ids: author.map(|a| vec![a]),
            group: None,
            health: false,
            person_id: None,
            to: None,
            held: false,
        });
    }
    Ok(out)
}
