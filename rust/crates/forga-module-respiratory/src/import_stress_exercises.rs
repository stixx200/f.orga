//! Stress exercises import (`respiratory-protection.stress-exercises`) – Nest `StressExercisesImport.run`.
//!
//! One row per run with personnel number or name, date and kJ, as breathing apparatus training facilities export
//! them. Without a "passed" column the kJ limit of the rule decides. A kind containing "Strecke" / "track" is a run of
//! the breathing apparatus track with work and duration from the rule (`trackKilojoules`, `trackMinutes`). An existing
//! run of the same person on the same day (imported or manual) is updated.
//!
use std::collections::HashSet;
use std::sync::Arc;

use forga_core::history::{self, HistoryActor};
use forga_core::import_normalize::parse_date;
use forga_core::import_run::{
    ImportProfileRunner, ImportRow, ImportRunError, ImportRunFuture, ImportRunInput, ImportRunResult,
    SharedRunner,
};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::import_common::{
    berlin_today, can_evidence, department_ids_of, error_row, internal, match_person, members_today,
};
use crate::write;

const EVIDENCE_ENTITY: &str = "respiratory_protection.evidence";

const EVIDENCE: &str = "respiratory-protection.evidence";

pub fn runner() -> SharedRunner {
    Arc::new(StressExercisesRunner)
}

struct StressExercisesRunner;

impl ImportProfileRunner for StressExercisesRunner {
    fn run<'a>(
        &'a self,
        pool: &'a PgPool,
        rows: Vec<ImportRow>,
        input: ImportRunInput,
    ) -> ImportRunFuture<'a> {
        Box::pin(async move { run_stress_exercises(pool, rows, input).await })
    }
}

const YES: [&str; 9] = ["ja", "j", "yes", "y", "x", "1", "true", "bestanden", "passed"];
const NO: [&str; 7] = ["nein", "n", "no", "0", "false", "nicht bestanden", "failed"];

/// Optional whole number: `Ok(None)` = blank, `Err` = invalid.
fn whole_number(text: &str) -> Result<Option<i32>, ()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match text.replace(',', ".").parse::<f64>() {
        Ok(v) if v.is_finite() && v >= 0.0 && v.round() <= i32::MAX as f64 => Ok(Some(v.round() as i32)),
        _ => Err(()),
    }
}

/// Work and duration of the breathing apparatus track from the rule; other kinds have no fixed values.
async fn track_values(pool: &PgPool) -> Result<(Option<i32>, Option<i32>), ImportRunError> {
    let rule: Option<Value> =
        sqlx::query_scalar(r#"select value from core.setting where section = 'respiratory-protection.rule'"#)
            .fetch_optional(pool)
            .await
            .map_err(internal)?;
    let number = |key: &str| {
        rule.as_ref()
            .and_then(|r| r.get(key))
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
    };
    Ok((number("trackKilojoules"), number("trackMinutes")))
}

async fn run_stress_exercises(
    pool: &PgPool,
    rows: Vec<ImportRow>,
    input: ImportRunInput,
) -> Result<ImportRunResult, ImportRunError> {
    let today = berlin_today();
    let members = members_today(pool, &today).await?;
    let (track_kilojoules, track_minutes) = track_values(pool).await?;
    let actor = HistoryActor::from(&input.user);
    let mut results: Vec<Value> = Vec::new();
    let mut touched: HashSet<String> = HashSet::new();
    // One transaction: earlier rows of the file are visible to later ones; a preview writes nothing.
    let mut tx = pool.begin().await.map_err(internal)?;

    for ImportRow { row, values } in rows {
        let get = |k: &str| values.get(k).map(String::as_str).unwrap_or("");
        let kind_text = get("kind").to_lowercase();
        let kind = if kind_text.contains("strecke") || kind_text.contains("track") {
            "training-track"
        } else {
            "stress-exercise"
        };
        let (track_kj, track_min) =
            if kind == "training-track" { (track_kilojoules, track_minutes) } else { (None, None) };
        let label = if !get("personName").is_empty() { get("personName") } else { get("personnelNumber") }
            .to_string();
        let error = |code: &str, params: Value| error_row(row, &label, code, params);

        let Some(person_id) = match_person(&mut tx, &members, get("personnelNumber"), get("personName")).await?
        else {
            results.push(error("respiratory-protection.import.unknownPerson", json!({ "name": label })));
            continue;
        };
        let Some(date) = parse_date(get("date")) else {
            results.push(error("imports.invalidDate", json!({})));
            continue;
        };
        if date > today {
            results.push(error("respiratory-protection.dateInFuture", json!({ "date": date })));
            continue;
        }
        let (Ok(measured_kilojoules), Ok(measured_minutes)) =
            (whole_number(get("kilojoules")), whole_number(get("minutes")))
        else {
            results.push(error("respiratory-protection.import.invalidNumber", json!({})));
            continue;
        };
        let kilojoules = measured_kilojoules.or(track_kj);
        let minutes = measured_minutes.or(track_min);
        let passed_text = get("passed").trim().to_lowercase();
        if !passed_text.is_empty()
            && !YES.contains(&passed_text.as_str())
            && !NO.contains(&passed_text.as_str())
        {
            results.push(error("respiratory-protection.import.invalidPassed", json!({ "value": get("passed") })));
            continue;
        }
        if kilojoules.is_none() && passed_text.is_empty() {
            results.push(error("respiratory-protection.import.noResult", json!({})));
            continue;
        }
        let departments = department_ids_of(&mut tx, &person_id, &today).await?;
        if !can_evidence(&input.user, EVIDENCE, &departments) {
            results.push(error("auth.forbidden", json!({})));
            continue;
        }

        let passed: Option<bool> =
            if passed_text.is_empty() { None } else { Some(YES.contains(&passed_text.as_str())) };
        let facility = get("facility");
        let existing = sqlx::query(
            r#"select id, kilojoules, minutes, passed, facility
               from respiratory_protection.evidence
               where person_id = $1 and kind = $2 and date = $3 and source in ('import', 'manual')
               order by created_at limit 1"#,
        )
        .bind(&person_id)
        .bind(kind)
        .bind(&date)
        .fetch_optional(&mut *tx)
        .await
        .map_err(internal)?;

        let changed = existing.as_ref().is_some_and(|e| {
            e.get::<Option<i32>, _>("kilojoules") != kilojoules
                || e.get::<Option<i32>, _>("minutes") != minutes
                || e.get::<Option<bool>, _>("passed") != passed
                || e.get::<String, _>("facility") != facility
        });
        if !input.dry_run {
            match &existing {
                Some(e) if changed => {
                    let id = e.get::<Uuid, _>("id");
                    let before = history::load_fields(&mut *tx, EVIDENCE_ENTITY, id, &[], &[])
                        .await
                        .map_err(internal)?
                        .unwrap_or_default();
                    sqlx::query(
                        r#"update respiratory_protection.evidence
                           set kilojoules = $2, minutes = $3, passed = $4, facility = $5, version = version + 1
                           where id = $1"#,
                    )
                    .bind(id)
                    .bind(kilojoules)
                    .bind(minutes)
                    .bind(passed)
                    .bind(facility)
                    .execute(&mut *tx)
                    .await
                    .map_err(internal)?;
                    history::record_updated(&mut *tx, &actor, EVIDENCE_ENTITY, id, None, &before, &[])
                        .await
                        .map_err(internal)?;
                }
                Some(_) => {}
                None => {
                    let id = Uuid::now_v7();
                    sqlx::query(
                        r#"insert into respiratory_protection.evidence
                           (id, person_id, kind, date, kilojoules, minutes, passed, facility, source, source_id,
                            withdrawn, created_at, version)
                           values ($1, $2, $3, $4, $5, $6, $7, $8, 'import', null, false, now(), 1)"#,
                    )
                    .bind(id)
                    .bind(&person_id)
                    .bind(kind)
                    .bind(&date)
                    .bind(kilojoules)
                    .bind(minutes)
                    .bind(passed)
                    .bind(facility)
                    .execute(&mut *tx)
                    .await
                    .map_err(internal)?;
                    history::record_created(&mut *tx, &actor, EVIDENCE_ENTITY, id, None, &[])
                        .await
                        .map_err(internal)?;
                }
            }
        }
        touched.insert(person_id);
        let action = match &existing {
            Some(_) if changed => "update",
            Some(_) => "unchanged",
            None => "create",
        };
        results.push(json!({ "row": row, "action": action, "label": label, "messages": [] }));
    }
    tx.commit().await.map_err(internal)?;
    if !input.dry_run {
        let ids: Vec<String> = touched.into_iter().collect();
        // Nest `EvidenceService.refresh` after import: publish status.changed + pending red mail.
        let auth = forga_core::auth::AuthState {
            db: input.events.db.clone(),
            config: input.events.config.clone(),
        };
        write::refresh_and_notify(&auth, &ids).await.map_err(internal)?;
    }
    Ok(ImportRunResult::from_row_actions(input.dry_run, results))
}

#[cfg(test)]
mod tests {
    use super::whole_number;

    #[test]
    fn parses_whole_numbers() {
        assert_eq!(whole_number(""), Ok(None));
        assert_eq!(whole_number(" 85,4 "), Ok(Some(85)));
        assert_eq!(whole_number("90"), Ok(Some(90)));
        assert_eq!(whole_number("-1"), Err(()));
        assert_eq!(whole_number("abc"), Err(()));
    }
}
