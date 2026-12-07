//! Training sessions import (`training.sessions`) – Nest `SessionsImport.run`.
//!
//! One row per participant and session. A session is department + date + start + topic; importing again adds the
//! participants. Imported sessions are held but not closed. Rows without a person only carry the session.
//!
//! Deviation: a person listed twice for the same session is "unchanged" from the second row on, in the preview as
//! well as after the apply (Nest only notices this after the apply). Session-type create from the import dialog is
//! covered by `import_lookups` (not this runner).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::http::StatusCode;
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime, Offset, TimeZone, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::access::can_in;
use forga_core::history::{self, HistoryActor, HistoryParent};
use forga_core::import_normalize::{normalize_heading, parse_date};
use forga_core::import_run::{
    ImportProfileRunner, ImportRow, ImportRunError, ImportRunFuture, ImportRunInput, ImportRunResult,
    SharedRunner, ValueMappings,
};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

const SESSION: &str = "training.session";
const ATTENDANCE: &str = "training.attendance";
const ATTENDANCE_RENAMES: &[(&str, &str)] = &[("sessionId", "session")];
/// Nest create omits these; QR secret never appears in history.
const SESSION_CREATE_SKIP: &[&str] = &["checkInSecret", "closedAt", "closedBy"];

fn attendance_parent(session_id: Uuid) -> Option<HistoryParent> {
    Some(HistoryParent::new(SESSION, session_id))
}

pub fn runner() -> SharedRunner {
    Arc::new(SessionsRunner)
}

struct SessionsRunner;

impl ImportProfileRunner for SessionsRunner {
    fn run<'a>(
        &'a self,
        pool: &'a PgPool,
        rows: Vec<ImportRow>,
        input: ImportRunInput,
    ) -> ImportRunFuture<'a> {
        Box::pin(async move { run_sessions(pool, rows, input).await })
    }
}

fn internal<E: std::fmt::Debug>(error: E) -> ImportRunError {
    tracing::error!(?error, "import step failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal")
}

const KIND_SESSION_TYPE: &str = "session-type";
const PLAN: &str = "training.plan";

struct SessionType {
    key: String,
    name_de: String,
    name_en: String,
}

struct Department {
    id: String,
    name: String,
    short_name: String,
}

struct Member {
    id: String,
    key: String,
    /// Membership periods as ISO dates (`from`, `to`).
    periods: Vec<(String, Option<String>)>,
}

/// Words of a name, lowercase and sorted, so "Mustermann Max" equals "Max, Mustermann".
fn name_key(text: &str) -> String {
    let lower = text.to_lowercase();
    let mut words: Vec<&str> = lower
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| !w.is_empty())
        .collect();
    words.sort_unstable();
    words.join(" ")
}

/// "entschuldigt", "krank", "Urlaub" count as excused, "abwesend" as absent, everything else as present.
fn attendance_status(text: &str) -> &'static str {
    let lower = text.to_lowercase();
    if ["entschuldigt", "krank", "urlaub", "excused"].iter().any(|w| lower.contains(w)) {
        "excused"
    } else if ["abwesend", "unentschuldigt", "absent"].iter().any(|w| lower.contains(w)) {
        "absent"
    } else {
        "present"
    }
}

fn is_yes(text: &str) -> bool {
    matches!(
        text.trim().to_lowercase().as_str(),
        "ja" | "j" | "yes" | "true" | "wahr" | "1" | "x"
    )
}

/// `H:MM` or `H:MM:SS`.
fn parse_clock(text: &str) -> Option<NaiveTime> {
    let mut parts = text.split(':');
    let h = parts.next()?;
    let m = parts.next()?;
    let s = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let digits = |t: &str, len: std::ops::RangeInclusive<usize>| {
        len.contains(&t.len()) && t.chars().all(|c| c.is_ascii_digit())
    };
    if !digits(h, 1..=2) || !digits(m, 2..=2) || s.is_some_and(|s| !digits(s, 2..=2)) {
        return None;
    }
    NaiveTime::from_hms_opt(h.parse().ok()?, m.parse().ok()?, s.map_or(Some(0), |s| s.parse().ok())?)
}

/// Local Berlin time of `date` (`YYYY-MM-DD`) and `clock`; an empty or unreadable clock becomes `fallback`.
/// Like Nest `berlinTime`: the offset is the one valid at the local time read as UTC.
fn local_time(date: &str, clock: &str, fallback: &str) -> Option<DateTime<Utc>> {
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let clock = if clock.is_empty() { fallback } else { clock };
    let time = if clock.trim().is_empty() {
        NaiveTime::from_hms_opt(0, 0, 0)?
    } else {
        parse_clock(clock.trim()).or_else(|| parse_clock(fallback))?
    };
    let local: NaiveDateTime = day.and_time(time);
    let offset = Berlin.offset_from_utc_datetime(&local).fix().local_minus_utc();
    Some(Utc.from_utc_datetime(&(local - Duration::seconds(i64::from(offset)))))
}

/// `^(abteilung|abt\.?)\s*` removed.
fn strip_department_prefix(text: &str) -> String {
    let rest = if let Some(r) = text.strip_prefix("abteilung") {
        r
    } else if let Some(r) = text.strip_prefix("abt") {
        r.strip_prefix('.').unwrap_or(r)
    } else {
        text
    };
    rest.trim_start().to_string()
}

fn fail_group(results: &mut Vec<Value>, group: &[ImportRow], label: &str, code: &str, params: Value) {
    for r in group {
        results.push(json!({
            "row": r.row,
            "action": "error",
            "label": label,
            "messages": [{ "code": code, "params": params }],
        }));
    }
}

async fn run_sessions(
    pool: &PgPool,
    rows: Vec<ImportRow>,
    input: ImportRunInput,
) -> Result<ImportRunResult, ImportRunError> {
    let departments: Vec<Department> =
        sqlx::query(r#"select id::text as id, name, short_name from masterdata.department"#)
            .fetch_all(pool)
            .await
            .map_err(internal)?
            .into_iter()
            .map(|r| Department {
                id: r.get("id"),
                name: r.get("name"),
                short_name: r.get("short_name"),
            })
            .collect();
    let types: Vec<SessionType> =
        sqlx::query(r#"select key, name from training.session_type order by sort_order asc, key asc"#)
            .fetch_all(pool)
            .await
            .map_err(internal)?
            .into_iter()
            .map(|r| {
                let name: Value = r.get("name");
                SessionType {
                    key: r.get("key"),
                    name_de: name.get("de").and_then(Value::as_str).unwrap_or("").to_string(),
                    name_en: name.get("en").and_then(Value::as_str).unwrap_or("").to_string(),
                }
            })
            .collect();

    // Persons whose processing is not restricted (Art. 18), with their membership periods.
    let not_restricted = forga_core::privacy::not_restricted_sql(pool, "p.id::text").await;
    let mut members: Vec<Member> = Vec::new();
    let mut member_index: HashMap<String, usize> = HashMap::new();
    for r in sqlx::query(&format!(
        r#"select p.id::text as id, p.first_name, p.last_name, m."from"::text as m_from, m."to"::text as m_to
           from masterdata.person p
           join masterdata.membership m on m.person_id = p.id
           where true {not_restricted}
           order by p.id, m."from""#,
    ))
    .fetch_all(pool)
    .await
    .map_err(internal)?
    {
        let id: String = r.get("id");
        let idx = *member_index.entry(id.clone()).or_insert_with(|| {
            let first: String = r.get("first_name");
            let last: String = r.get("last_name");
            members.push(Member {
                id: id.clone(),
                key: name_key(&format!("{last} {first}")),
                periods: Vec::new(),
            });
            members.len() - 1
        });
        members[idx].periods.push((r.get("m_from"), r.get("m_to")));
    }

    let remembered = if let Some(r) = input.remembered.clone() {
        r
    } else {
        let mut remembered: HashMap<String, HashMap<String, String>> = HashMap::new();
        for r in sqlx::query(r#"select kind, normalized, key from core.import_mapping where kind = $1"#)
            .bind(KIND_SESSION_TYPE)
            .fetch_all(pool)
            .await
            .map_err(internal)?
        {
            remembered
                .entry(r.get("kind"))
                .or_default()
                .insert(r.get("normalized"), r.get("key"));
        }
        remembered
    };
    let mut mappings = ValueMappings::new(input.mappings.clone(), remembered);

    // A session is department + date + start + topic; groups keep the order of their first row.
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<ImportRow>> = HashMap::new();
    for row in rows {
        let v = &row.values;
        let get = |k: &str| v.get(k).map(String::as_str).unwrap_or("");
        let key = [normalize_heading(get("department")), get("date").to_string(), get("start").to_string(), get("title").to_string()]
            .join("|");
        if !groups.contains_key(&key) {
            order.push(key.clone());
        }
        groups.entry(key).or_default().push(row);
    }

    let mut results: Vec<Value> = Vec::new();
    // One transaction: a part of a large import is taken over completely or not at all. A preview writes nothing.
    let mut tx = pool.begin().await.map_err(internal)?;
    // Nest `SessionsImport.apply` flush → HistorySubscriber on SessionEntity / AttendanceEntity.
    let actor = HistoryActor::from(&input.user);

    for key in order {
        let group = groups.remove(&key).unwrap_or_default();
        let first = &group[0].values;
        let get = |k: &str| first.get(k).map(String::as_str).unwrap_or("");
        let label = format!("{} {}", get("date"), get("title")).trim().to_string();

        let date = parse_date(get("date"));
        let department_text = get("department");
        let wanted = strip_department_prefix(&department_text.to_lowercase());
        let wanted = normalize_heading(&wanted);
        let department = departments.iter().find(|d| {
            normalize_heading(&d.short_name) == wanted
                || normalize_heading(&d.name) == normalize_heading(department_text)
        });
        let Some(date) = date else {
            fail_group(&mut results, &group, &label, "imports.invalidDate", json!({}));
            continue;
        };
        let Some(department) = department else {
            fail_group(
                &mut results,
                &group,
                &label,
                "masterdata.import.unknownDepartment",
                json!({ "name": department_text }),
            );
            continue;
        };
        if !can_in(&input.user, PLAN, &department.id) {
            fail_group(&mut results, &group, &label, "auth.forbidden", json!({}));
            continue;
        }

        // Unknown types become exercises unless the user chose a type for them.
        let type_source = get("type").trim().to_string();
        let type_text = normalize_heading(&type_source);
        // Names first, then the chosen or remembered mappings; the user is asked only if neither matches.
        let matched: Option<&SessionType> = if type_text.is_empty() {
            None
        } else {
            types
                .iter()
                .find(|t| {
                    t.key == type_text
                        || normalize_heading(&t.name_de) == type_text
                        || normalize_heading(&t.name_en) == type_text
                })
                .or_else(|| {
                    mappings
                        .mapped(KIND_SESSION_TYPE, &type_source)
                        .and_then(|k| types.iter().find(|t| t.key == k))
                })
        };
        let Some(session_type) = matched.or_else(|| types.iter().find(|t| t.key == "exercise")).or(types.first()) else {
            fail_group(&mut results, &group, &label, "training.unknownType", json!({ "key": type_source }));
            continue;
        };
        let (Some(starts_at), end) = (local_time(&date, get("start"), "19:00"), get("end")) else {
            fail_group(&mut results, &group, &label, "imports.invalidDate", json!({}));
            continue;
        };
        let ends_at = if end.is_empty() {
            Some(starts_at + Duration::hours(2))
        } else {
            local_time(&date, end, "21:00")
        };
        let Some(ends_at) = ends_at else {
            fail_group(&mut results, &group, &label, "imports.invalidDate", json!({}));
            continue;
        };

        let on_date: Vec<&Member> = members
            .iter()
            .filter(|m| {
                m.periods
                    .iter()
                    .any(|(from, to)| from.as_str() <= date.as_str() && to.as_ref().is_none_or(|t| t.as_str() >= date.as_str()))
            })
            .collect();

        let existing = sqlx::query(
            r#"select id, status from training.session
               where title = $1 and starts_at = $2 and $3 = any(department_ids)
               limit 1"#,
        )
        .bind(get("title"))
        .bind(starts_at)
        .bind(&department.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(internal)?;
        let mut session_id: Option<Uuid> = None;
        let mut seen: HashSet<String> = HashSet::new();
        if let Some(s) = &existing {
            let status: String = s.get("status");
            if status == "closed" {
                fail_group(&mut results, &group, &label, "training.closed", json!({}));
                continue;
            }
            let id: Uuid = s.get("id");
            session_id = Some(id);
            seen = sqlx::query_scalar::<_, String>(r#"select person_id from training.attendance where session_id = $1"#)
                .bind(id)
                .fetch_all(&mut *tx)
                .await
                .map_err(internal)?
                .into_iter()
                .collect();
        }
        let created = existing.is_none();
        // The type only matters for new sessions.
        let mut messages: Vec<Value> = Vec::new();
        if created && !type_source.is_empty() && matched.is_none() {
            messages.push(json!({
                "code": "training.import.unknownType",
                "params": { "kind": KIND_SESSION_TYPE, "value": type_source },
            }));
            mappings.unmatch(KIND_SESSION_TYPE, &type_source);
        }
        if created && !input.dry_run {
            let id = Uuid::now_v7();
            sqlx::query(
                r#"insert into training.session
                   (id, type, title, starts_at, ends_at, department_ids, instructor_ids, status, version)
                   values ($1, $2, $3, $4, $5, $6, '{}', 'held', 1)"#,
            )
            .bind(id)
            .bind(&session_type.key)
            .bind(get("title"))
            .bind(starts_at)
            .bind(ends_at)
            .bind(vec![department.id.clone()])
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            history::record_created_skipping(
                &mut *tx,
                &actor,
                SESSION,
                id,
                None,
                &[],
                SESSION_CREATE_SKIP,
            )
            .await
            .map_err(internal)?;
            session_id = Some(id);
        }

        for (position, ImportRow { row, values }) in group.iter().enumerate() {
            let value = |k: &str| values.get(k).map(String::as_str);
            // Messages about the session appear once, at its first row.
            let row_messages = if position == 0 { messages.clone() } else { Vec::new() };
            let person_name = value("personName").unwrap_or("");
            let personnel_number = value("personnelNumber").unwrap_or("");
            // A row without a person only carries the session (e.g. a session without participants).
            if person_name.trim().is_empty() && personnel_number.trim().is_empty() {
                results.push(json!({
                    "row": row,
                    "action": if created { "create" } else { "unchanged" },
                    "label": label,
                    "messages": row_messages,
                }));
                continue;
            }
            // Personnel number first, otherwise "Last First" in any order among the members on that day.
            let person_id: Option<String> = if !personnel_number.is_empty() {
                sqlx::query_scalar::<_, String>(r#"select id::text from masterdata.person where personnel_number = $1"#)
                    .bind(personnel_number)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(internal)?
            } else {
                let wanted = name_key(person_name);
                on_date.iter().find(|m| m.key == wanted).map(|m| m.id.clone())
            };
            let Some(person_id) = person_id else {
                let name = value("personName").or(value("personnelNumber")).unwrap_or("");
                results.push(json!({
                    "row": row,
                    "action": "error",
                    "label": label,
                    "messages": [{ "code": "training.import.unknownPerson", "params": { "name": name } }],
                }));
                continue;
            };
            let exists = seen.contains(&person_id);
            if !exists {
                if let (Some(session_id), false) = (session_id, input.dry_run) {
                    let attendance_id = Uuid::now_v7();
                    sqlx::query(
                        r#"insert into training.attendance
                           (id, session_id, person_id, status, breathing_apparatus, injured)
                           values ($1, $2, $3, $4, $5, false)"#,
                    )
                    .bind(attendance_id)
                    .bind(session_id)
                    .bind(&person_id)
                    .bind(attendance_status(value("attendance").unwrap_or("")))
                    .bind(is_yes(value("breathingApparatus").unwrap_or("")))
                    .execute(&mut *tx)
                    .await
                    .map_err(internal)?;
                    history::record_created_skipping(
                        &mut *tx,
                        &actor,
                        ATTENDANCE,
                        attendance_id,
                        attendance_parent(session_id),
                        ATTENDANCE_RENAMES,
                        &[],
                    )
                    .await
                    .map_err(internal)?;
                }
                seen.insert(person_id);
            }
            let action = if exists {
                "unchanged"
            } else if created {
                "create"
            } else {
                "update"
            };
            results.push(json!({ "row": row, "action": action, "label": label, "messages": row_messages }));
        }
    }
    tx.commit().await.map_err(internal)?;

    results.sort_by_key(|r| r.get("row").and_then(Value::as_u64).unwrap_or(0));
    let mut result = ImportRunResult::from_row_actions(input.dry_run, results);
    let (unmatched, used) = mappings.into_unmatched_and_used();
    result.unmatched = unmatched;
    result.used = used;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_time_uses_berlin_offset() {
        assert_eq!(local_time("2025-01-15", "19:00", "19:00").unwrap().to_rfc3339(), "2025-01-15T18:00:00+00:00");
        assert_eq!(local_time("2025-07-15", "", "19:00").unwrap().to_rfc3339(), "2025-07-15T17:00:00+00:00");
        assert_eq!(local_time("2025-07-15", "x", "21:00").unwrap().to_rfc3339(), "2025-07-15T19:00:00+00:00");
    }

    #[test]
    fn attendance_status_words() {
        assert_eq!(attendance_status("Urlaub"), "excused");
        assert_eq!(attendance_status("abwesend"), "absent");
        assert_eq!(attendance_status("ja"), "present");
    }
}
