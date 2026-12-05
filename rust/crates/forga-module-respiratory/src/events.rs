//! Event subscribers of the respiratory-protection module (Nest `EvidenceService.onModuleInit`, `evidence.service.ts`).
//!
//! Ported: `incidents.report.released` → [`from_incident`], `incidents.report.unlocked` → [`withdraw`],
//! `training.session.closed` → [`from_training`], `training.session.reopened` → clear training evidence.
//! Afterwards the traffic lights of the affected persons are checked (`write::refresh_and_notify`).

use anyhow::Context;
use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::auth::AuthState;
use forga_core::events::{self, names, EventContext};
use forga_core::history::{self, HistoryActor};
use serde_json::Value;
use sqlx::Row;
use std::collections::HashMap;
use uuid::Uuid;

use crate::fitness::FitnessRule;
use crate::write::{load_rule, refresh_and_notify};

const ENTITY: &str = "respiratory_protection.evidence";

/// Evidence kinds of the training module mapped to ours (Nest `FROM_TRAINING`).
fn from_training_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "stress-exercise" => Some("stress-exercise"),
        "training-track" => Some("training-track"),
        "briefing" => Some("briefing"),
        "exercise-under-ba" => Some("exercise"),
        "chemical-suit-exercise" => Some("chemical-suit"),
        _ => None,
    }
}

/// Work and duration of the Atemschutzstrecke from the rule; other kinds have no fixed values.
fn track_values(kind: &str, rule: &FitnessRule) -> (Option<i32>, Option<i32>) {
    if kind == "training-track" {
        (rule.track_kilojoules, rule.track_minutes)
    } else {
        (None, None)
    }
}

/// Registers the subscribers on the process-wide bus; call once at startup (repeated calls are ignored).
pub fn register_events() {
    events::subscribe(names::INCIDENTS_REPORT_RELEASED, "respiratory-protection.fromIncident", |ctx, payload| async move {
        from_incident(&ctx, &payload).await
    });
    events::subscribe(names::INCIDENTS_REPORT_SAVED, "respiratory-protection.fromSavedIncident", |ctx, payload| async move {
        from_incident(&ctx, &payload).await
    });
    events::subscribe(names::INCIDENTS_REPORT_UNLOCKED, "respiratory-protection.withdrawIncident", |ctx, payload| async move {
        let report_id = payload.get("reportId").and_then(Value::as_str).context("reportId missing")?;
        withdraw(&ctx, report_id).await
    });
    events::subscribe(names::TRAINING_SESSION_CLOSED, "respiratory-protection.fromTraining", |ctx, payload| async move {
        from_training(&ctx, &payload).await
    });
    // Reopened: evidence of the session is removed until it is closed again (Nest `replace('training', …, [])`).
    events::subscribe(names::TRAINING_SESSION_REOPENED, "respiratory-protection.withdrawTraining", |ctx, payload| async move {
        let session_id = payload.get("sessionId").and_then(Value::as_str).context("sessionId missing")?;
        replace(&ctx, "training", session_id, &[]).await
    });
}

/// One evidence row to create.
#[derive(Debug, Clone, PartialEq)]
struct EvidenceRow {
    person_id: String,
    kind: &'static str,
    date: String,
    minutes: Option<i32>,
    device: Option<String>,
    kilojoules: Option<i32>,
    passed: Option<bool>,
    note: String,
}

/// The rows a released report stands for (Nest `fromIncident`).
fn rows_of_incident(event: &Value, date: &str, note: &str) -> Vec<EvidenceRow> {
    let personnel = event.get("personnel").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut rows = Vec::new();
    for p in &personnel {
        if p.get("breathingApparatus").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(person_id) = p.get("personId").and_then(Value::as_str) else { continue };
        let minutes = p.get("breathingMinutes").and_then(Value::as_i64).map(|m| m as i32);
        let device = p.get("breathingDevice").and_then(Value::as_str).map(str::to_string);
        rows.push(EvidenceRow {
            person_id: person_id.to_string(),
            kind: "incident",
            date: date.to_string(),
            minutes,
            device: device.clone(),
            kilojoules: None,
            passed: None,
            note: note.to_string(),
        });
        // A chemical suit operation also counts as the yearly chemical suit evidence.
        if p.get("chemicalSuit").and_then(Value::as_bool) == Some(true) {
            rows.push(EvidenceRow {
                person_id: person_id.to_string(),
                kind: "chemical-suit",
                date: date.to_string(),
                minutes,
                device,
                kilojoules: None,
                passed: None,
                note: note.to_string(),
            });
        }
    }
    rows
}

/// "Keyword · location · Nr. dispatch number" (empty parts left out).
fn note_of(keyword: &str, location: &str, dispatch_number: &str) -> String {
    let number = if dispatch_number.is_empty() { String::new() } else { format!("Nr. {dispatch_number}") };
    [keyword.to_string(), location.to_string(), number]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Nest `locationText`: "street number, postal code city, district".
fn location_text(location: &Value) -> String {
    let part = |key: &str| location.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let join = |items: &[String], separator: &str| items.iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(separator);
    join(
        &[
            join(&[part("street"), part("houseNumber")], " "),
            join(&[part("postalCode"), part("city")], " "),
            part("district"),
        ],
        ", ",
    )
}

pub async fn from_incident(ctx: &EventContext, event: &Value) -> anyhow::Result<()> {
    let report_id = event.get("reportId").and_then(Value::as_str).context("reportId missing")?;
    let alarmed_at = DateTime::parse_from_rfc3339(event.get("alarmedAt").and_then(Value::as_str).context("alarmedAt missing")?)?
        .with_timezone(&Utc);
    let date = alarmed_at.with_timezone(&Berlin).format("%Y-%m-%d").to_string();
    let text = |key: &str| event.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let location: Option<Value> = match Uuid::parse_str(report_id) {
        Ok(id) => sqlx::query_scalar(
            "select i.location from incidents.report r join incidents.incident i on i.id = r.incident_id where r.id = $1",
        )
        .bind(id)
        .fetch_optional(ctx.pool())
        .await?,
        Err(_) => None,
    };
    let note = note_of(&text("alarmKeyword"), &location.as_ref().map(location_text).unwrap_or_default(), &text("dispatchNumber"));
    replace(ctx, "incidents", report_id, &rows_of_incident(event, &date, &note)).await
}

/// Records of a closed session; closing again replaces them (Nest `fromTraining`).
pub async fn from_training(ctx: &EventContext, event: &Value) -> anyhow::Result<()> {
    let session_id = event.get("sessionId").and_then(Value::as_str).context("sessionId missing")?;
    let title = event.get("title").and_then(Value::as_str).unwrap_or_default();
    let attendances = event.get("attendances").and_then(Value::as_array).cloned().unwrap_or_default();
    let minutes: HashMap<String, i32> = attendances
        .iter()
        .filter_map(|a| {
            let person_id = a.get("personId").and_then(Value::as_str)?;
            let m = a.get("minutes").and_then(Value::as_i64).map(|v| v as i32)?;
            Some((person_id.to_string(), m))
        })
        .collect();
    let rule = load_rule(ctx.pool()).await.map_err(api_error)?;
    let records = event.get("records").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut rows = Vec::new();
    for r in &records {
        let Some(person_id) = r.get("personId").and_then(Value::as_str) else { continue };
        let Some(record_kind) = r.get("kind").and_then(Value::as_str) else { continue };
        let Some(kind) = from_training_kind(record_kind) else { continue };
        let date = r.get("date").and_then(Value::as_str).unwrap_or_default().to_string();
        let (track_kj, track_minutes) = track_values(kind, &rule);
        let kilojoules = r.get("kilojoules").and_then(Value::as_i64).map(|v| v as i32).or(track_kj);
        let passed = r.get("passed").and_then(Value::as_bool);
        let minutes = track_minutes.or_else(|| minutes.get(person_id).copied());
        rows.push(EvidenceRow {
            person_id: person_id.to_string(),
            kind,
            date,
            minutes,
            device: None,
            kilojoules,
            passed,
            note: title.to_string(),
        });
    }
    replace(ctx, "training", session_id, &rows).await
}

/// Nest `replace(source, sourceId, rows)`: the evidence of the source is removed and created again.
async fn replace(ctx: &EventContext, source: &str, source_id: &str, rows: &[EvidenceRow]) -> anyhow::Result<()> {
    let actor = HistoryActor::system();
    let mut tx = ctx.pool().begin().await?;
    let existing = sqlx::query("select id, person_id from respiratory_protection.evidence where source = $1 and source_id = $2")
        .bind(source)
        .bind(source_id)
        .fetch_all(&mut *tx)
        .await?;
    let mut persons: Vec<String> = existing.iter().map(|r| r.get::<String, _>("person_id")).collect();
    for row in &existing {
        let id: Uuid = row.get("id");
        history::record_deleted(&mut tx, &actor, ENTITY, id, None).await.map_err(api_error)?;
        sqlx::query("delete from respiratory_protection.evidence where id = $1").bind(id).execute(&mut *tx).await?;
    }
    for row in rows {
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into respiratory_protection.evidence
               (id, person_id, kind, date, device, minutes, kilojoules, passed, note, source, source_id, withdrawn, created_at, version)
               values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, false, now(), 1)"#,
        )
        .bind(id)
        .bind(&row.person_id)
        .bind(row.kind)
        .bind(&row.date)
        .bind(&row.device)
        .bind(row.minutes)
        .bind(row.kilojoules)
        .bind(row.passed)
        .bind(&row.note)
        .bind(source)
        .bind(source_id)
        .execute(&mut *tx)
        .await?;
        history::record_created(&mut tx, &actor, ENTITY, id, None, &[]).await.map_err(api_error)?;
        persons.push(row.person_id.clone());
    }
    tx.commit().await?;
    let auth = AuthState {
        db: ctx.db.clone(),
        config: ctx.config.clone(),
    };
    refresh_and_notify(&auth, &persons).await.map_err(api_error)?;
    Ok(())
}

/// An unlocked report: its evidence no longer counts until it is released again (`withdrawn = true`).
pub async fn withdraw(ctx: &EventContext, report_id: &str) -> anyhow::Result<()> {
    let actor = HistoryActor::system();
    let mut tx = ctx.pool().begin().await?;
    let rows = sqlx::query("select id, person_id from respiratory_protection.evidence where source = 'incidents' and source_id = $1")
        .bind(report_id)
        .fetch_all(&mut *tx)
        .await?;
    let mut persons = Vec::new();
    for row in &rows {
        let id: Uuid = row.get("id");
        persons.push(row.get::<String, _>("person_id"));
        let before = history::load_fields(&mut tx, ENTITY, id, &[], &[]).await.map_err(api_error)?.unwrap_or_default();
        sqlx::query("update respiratory_protection.evidence set withdrawn = true where id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        if history::record_updated(&mut tx, &actor, ENTITY, id, None, &before, &[]).await.map_err(api_error)? {
            history::bump_version(&mut tx, ENTITY, id).await.map_err(api_error)?;
        }
    }
    tx.commit().await?;
    let auth = AuthState {
        db: ctx.db.clone(),
        config: ctx.config.clone(),
    };
    refresh_and_notify(&auth, &persons).await.map_err(api_error)?;
    Ok(())
}

fn api_error(error: forga_core::error::ForgaError) -> anyhow::Error {
    anyhow::anyhow!("{}", error.body.code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_breathing_apparatus_wearers_leave_evidence_and_a_suit_adds_a_row() {
        let event = json!({ "personnel": [
            { "personId": "a", "breathingApparatus": true, "breathingMinutes": 15, "chemicalSuit": true, "breathingDevice": "compressed-air" },
            { "personId": "b", "breathingApparatus": false, "chemicalSuit": true },
            { "personId": "c", "breathingApparatus": true, "breathingMinutes": null, "chemicalSuit": false, "breathingDevice": null },
        ]});
        let rows = rows_of_incident(&event, "2026-03-15", "B2");
        let summary: Vec<_> = rows.iter().map(|r| (r.person_id.as_str(), r.kind, r.minutes)).collect();
        assert_eq!(summary, [("a", "incident", Some(15)), ("a", "chemical-suit", Some(15)), ("c", "incident", None)]);
        assert_eq!(rows[0].device.as_deref(), Some("compressed-air"));
    }

    #[test]
    fn note_and_location_follow_nest() {
        let location = json!({ "street": "Hauptstr.", "houseNumber": "1", "postalCode": "12345", "city": "Musterstadt", "district": "Nord" });
        assert_eq!(location_text(&location), "Hauptstr. 1, 12345 Musterstadt, Nord");
        assert_eq!(note_of("B2", "Hauptstr. 1", "L-1"), "B2 · Hauptstr. 1 · Nr. L-1");
        assert_eq!(note_of("B2", "", ""), "B2");
    }

    #[test]
    fn training_kinds_map_like_nest() {
        assert_eq!(from_training_kind("stress-exercise"), Some("stress-exercise"));
        assert_eq!(from_training_kind("exercise-under-ba"), Some("exercise"));
        assert_eq!(from_training_kind("chemical-suit-exercise"), Some("chemical-suit"));
        assert_eq!(from_training_kind("unknown"), None);
    }
}
