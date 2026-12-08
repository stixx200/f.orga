//! Medical examinations import (`respiratory-protection.examinations`) – Nest `ExaminationsImport.run`.
//!
//! One row per examination with personnel number or name, date, "valid until" (after the date) and optionally the
//! result in the wording of DGUV G 26; findings are not taken over. An existing examination of the same person on the
//! same day is updated (a missing result column keeps the stored result).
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

const EXAMINATIONS: &str = "respiratory-protection.examinations";

pub fn runner() -> SharedRunner {
    Arc::new(ExaminationsRunner)
}

struct ExaminationsRunner;

impl ImportProfileRunner for ExaminationsRunner {
    fn run<'a>(
        &'a self,
        pool: &'a PgPool,
        rows: Vec<ImportRow>,
        input: ImportRunInput,
    ) -> ImportRunFuture<'a> {
        Box::pin(async move { run_examinations(pool, rows, input).await })
    }
}

const RESULTS: [&str; 4] = ["no-concerns", "no-concerns-limited", "no-concerns-conditional", "concerns"];

/// `text` contains `word` with no ASCII word character on either side (JavaScript `\bword\b`).
fn has_word(text: &str, word: &str) -> bool {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    text.match_indices(word).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + word.len()..].chars().next();
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
}

/// Result of the certificate; outer `None` = not recognised, inner `None` = blank (no result).
/// Only a text with "keine"/"no" counts as without concerns; "befristete gesundheitliche Bedenken" are concerns.
fn parse_result(value: &str) -> Option<Option<&'static str>> {
    let text = value.trim().to_lowercase();
    if text.is_empty() {
        return Some(None);
    }
    if let Some(known) = RESULTS.iter().find(|r| **r == text) {
        return Some(Some(known));
    }
    if has_word(&text, "keine") || has_word(&text, "no") {
        if text.contains("voraussetzung") || text.contains("condition") {
            return Some(Some("no-concerns-conditional"));
        }
        if text.contains("befrist") || text.contains("limited") {
            return Some(Some("no-concerns-limited"));
        }
        return Some(Some("no-concerns"));
    }
    if text.contains("bedenken") || text.contains("concerns") {
        return Some(Some("concerns"));
    }
    None
}

async fn run_examinations(
    pool: &PgPool,
    rows: Vec<ImportRow>,
    input: ImportRunInput,
) -> Result<ImportRunResult, ImportRunError> {
    let today = berlin_today();
    let members = members_today(pool, &today).await?;
    let actor = HistoryActor::from(&input.user);
    let mut results: Vec<Value> = Vec::new();
    let mut touched: HashSet<String> = HashSet::new();
    // One transaction: earlier rows of the file are visible to later ones; a preview writes nothing.
    let mut tx = pool.begin().await.map_err(internal)?;

    for ImportRow { row, values } in rows {
        let get = |k: &str| values.get(k).map(String::as_str).unwrap_or("");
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
        let valid_until = if get("validUntil").is_empty() { None } else { parse_date(get("validUntil")) };
        if !get("validUntil").is_empty() && valid_until.is_none() {
            results.push(error("imports.invalidDate", json!({})));
            continue;
        }
        if valid_until.as_ref().is_some_and(|v| *v <= date) {
            results.push(error("respiratory-protection.validUntilNotAfterDate", json!({})));
            continue;
        }
        let Some(result) = parse_result(get("result")) else {
            results.push(error(
                "respiratory-protection.import.unknownResult",
                json!({ "value": get("result") }),
            ));
            continue;
        };
        let departments = department_ids_of(&mut tx, &person_id, &today).await?;
        if !can_evidence(&input.user, EXAMINATIONS, &departments) {
            results.push(error("auth.forbidden", json!({})));
            continue;
        }

        // Without a result column, a stored result stays.
        let examiner = get("examiner");
        let restrictions = get("restrictions");
        let existing = sqlx::query(
            r#"select id, valid_until, examiner, restrictions, result
               from respiratory_protection.evidence
               where person_id = $1 and kind = 'examination' and date = $2
               order by created_at limit 1"#,
        )
        .bind(&person_id)
        .bind(&date)
        .fetch_optional(&mut *tx)
        .await
        .map_err(internal)?;

        let changed = existing.as_ref().is_some_and(|e| {
            e.get::<Option<String>, _>("valid_until") != valid_until
                || e.get::<String, _>("examiner") != examiner
                || e.get::<String, _>("restrictions") != restrictions
                || result.is_some_and(|r| e.get::<Option<String>, _>("result").as_deref() != Some(r))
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
                           set valid_until = $2, examiner = $3, restrictions = $4,
                               result = coalesce($5, result), version = version + 1
                           where id = $1"#,
                    )
                    .bind(id)
                    .bind(&valid_until)
                    .bind(examiner)
                    .bind(restrictions)
                    .bind(result)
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
                           (id, person_id, kind, date, valid_until, result, examiner, restrictions, source,
                            source_id, withdrawn, created_at, version)
                           values ($1, $2, 'examination', $3, $4, $5, $6, $7, 'import', null, false, now(), 1)"#,
                    )
                    .bind(id)
                    .bind(&person_id)
                    .bind(&date)
                    .bind(&valid_until)
                    .bind(result)
                    .bind(examiner)
                    .bind(restrictions)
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
    use super::parse_result;

    #[test]
    fn parses_results() {
        assert_eq!(parse_result(""), Some(None));
        assert_eq!(parse_result("concerns"), Some(Some("concerns")));
        assert_eq!(parse_result("keine Bedenken"), Some(Some("no-concerns")));
        assert_eq!(parse_result("befristet keine Bedenken"), Some(Some("no-concerns-limited")));
        assert_eq!(
            parse_result("keine Bedenken unter bestimmten Voraussetzungen"),
            Some(Some("no-concerns-conditional"))
        );
        assert_eq!(parse_result("befristete gesundheitliche Bedenken"), Some(Some("concerns")));
        assert_eq!(parse_result("no concerns under conditions"), Some(Some("no-concerns-conditional")));
        assert_eq!(parse_result("unbekannt"), None);
    }

    #[test]
    fn reads_the_results_of_the_certificate_and_keeps_befristete_bedenken_as_concerns() {
        assert_eq!(parse_result(""), Some(None));
        assert_eq!(parse_result("keine gesundheitlichen Bedenken"), Some(Some("no-concerns")));
        assert_eq!(parse_result("befristet keine Bedenken"), Some(Some("no-concerns-limited")));
        assert_eq!(parse_result("Keine Bedenken unter bestimmten Voraussetzungen"), Some(Some("no-concerns-conditional")));
        assert_eq!(parse_result("dauernde gesundheitliche Bedenken"), Some(Some("concerns")));
        assert_eq!(parse_result("befristete gesundheitliche Bedenken"), Some(Some("concerns")));
        assert_eq!(parse_result("no-concerns-limited"), Some(Some("no-concerns-limited")));
        assert_eq!(parse_result("tauglich"), None);
    }
}
