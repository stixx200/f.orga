//! Duty-officer roster import (`duty-officer.roster`) – Nest `DutyRosterImport.run`.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::history::{self, HistoryActor};
use forga_core::import_normalize::normalize_heading;
use forga_core::import_parse::calendar_time;
use forga_core::import_run::{
    ImportProfileRunner, ImportRow, ImportRunError, ImportRunFuture, ImportRunInput, ImportRunResult,
    SharedRunner, SyncEntry, SyncFuture,
};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::DUTY_ENTITY;

pub fn runner() -> SharedRunner {
    Arc::new(DutyRosterRunner)
}

struct DutyRosterRunner;

impl ImportProfileRunner for DutyRosterRunner {
    fn run<'a>(
        &'a self,
        pool: &'a PgPool,
        rows: Vec<ImportRow>,
        input: ImportRunInput,
    ) -> ImportRunFuture<'a> {
        Box::pin(async move { run_roster(pool, rows, input).await })
    }

    fn supports_sync(&self) -> bool {
        true
    }

    fn sync_entries<'a>(&'a self, pool: &'a PgPool, uids: Vec<String>) -> SyncFuture<'a, Vec<SyncEntry>> {
        Box::pin(async move {
            let rows = sqlx::query(
                r#"select d.external_uid, d."from", d.version, p.first_name, p.last_name
                   from duty_officer.duty_assignment d
                   left join masterdata.person p on p.id::text = d.person_id
                   where d.external_uid = any($1)"#,
            )
            .bind(&uids)
            .fetch_all(pool)
            .await
            .map_err(|_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;
            Ok(rows
                .into_iter()
                .filter_map(|r| {
                    let uid: String = r.get::<Option<String>, _>("external_uid")?;
                    let first: Option<String> = r.get("first_name");
                    let last: Option<String> = r.get("last_name");
                    let from: DateTime<Utc> = r.get("from");
                    let name = format!("{} {}", first.unwrap_or_default(), last.unwrap_or_default()).trim().to_string();
                    Some(SyncEntry { uid, from, label: format!("{name} ({})", berlin_date(from)), version: r.get("version") })
                })
                .collect())
        })
    }

    fn delete_entries<'a>(
        &'a self,
        pool: &'a PgPool,
        entries: Vec<(String, i32)>,
        input: ImportRunInput,
    ) -> SyncFuture<'a, Vec<String>> {
        Box::pin(async move {
            let internal = |_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal");
            let actor = HistoryActor::from(&input.user);
            let mut tx = pool.begin().await.map_err(internal)?;
            let mut deleted = Vec::new();
            let mut gone = Vec::new();
            for (uid, version) in entries {
                // Checked again inside the transaction: an entry edited or taken over in the meantime stays.
                let row = sqlx::query(
                    r#"select id, person_id, kind, "from", "to", notes, external_uid, version
                       from duty_officer.duty_assignment
                       where external_uid = $1 and version = $2 and "from" >= now() for update"#,
                )
                .bind(&uid)
                .bind(version)
                .fetch_optional(&mut *tx)
                .await
                .map_err(internal)?;
                let Some(row) = row else { continue };
                let id: Uuid = row.get("id");
                history::record_deleted(&mut tx, &actor, DUTY_ENTITY, id, None).await.map_err(|_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;
                sqlx::query(r#"delete from duty_officer.duty_assignment where id = $1"#).bind(id).execute(&mut *tx).await.map_err(internal)?;
                deleted.push(uid);
                gone.push(row);
            }
            tx.commit().await.map_err(internal)?;
            crate::duty_events::publish_deleted_rows(&input.events, &gone).await;
            Ok(deleted)
        })
    }
}

fn berlin_date(ts: DateTime<Utc>) -> String {
    ts.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

fn match_person<'a>(
    title: &str,
    persons: &'a [(String, String, String)],
) -> Vec<&'a (String, String, String)> {
    let text = format!(
        " {} ",
        normalize_heading(&title.replace(',', " ").split_whitespace().collect::<Vec<_>>().join(" "))
    );
    let compact = normalize_heading(title);
    persons
        .iter()
        .filter(|(_, first, last)| {
            let first_n = normalize_heading(first);
            let last_n = normalize_heading(last);
            compact.contains(&format!("{first_n}{last_n}"))
                || compact.contains(&format!("{last_n}{first_n}"))
                || text.contains(&format!(" {first_n}{last_n} "))
        })
        .collect()
}

async fn members_on(pool: &PgPool, date: &str) -> Result<Vec<(String, String, String)>, ImportRunError> {
    // Nest `directory.membersOn(date)`: Art. 18 restricted persons are left out of matching while privacy is active.
    let not_restricted = forga_core::privacy::not_restricted_sql(pool, "p.id::text").await;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"select distinct p.id::text as id, p.first_name, p.last_name
           from masterdata.person p
           join masterdata.membership m on m.person_id = p.id
           where true {not_restricted}
             and m."from"::text <= $1
             and (m."to" is null or m."to"::text >= $1)"#,
    )))
    .bind(date)
    .fetch_all(pool)
    .await
    .map_err(|_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.get::<String, _>("id"),
                r.get::<String, _>("first_name"),
                r.get::<String, _>("last_name"),
            )
        })
        .collect())
}

async fn default_kind(pool: &PgPool) -> Result<Option<String>, ImportRunError> {
    let value: Option<Value> = sqlx::query_scalar(
        r#"select value from core.setting where section = 'duty-officer.general'"#,
    )
    .fetch_optional(pool)
    .await
    .map_err(|_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;
    Ok(value
        .as_ref()
        .and_then(|v| v.get("dutyKinds"))
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|k| k.get("key"))
        .and_then(|v| v.as_str())
        .map(str::to_string))
}

async fn run_roster(
    pool: &PgPool,
    rows: Vec<ImportRow>,
    input: ImportRunInput,
) -> Result<ImportRunResult, ImportRunError> {
    let kind = default_kind(pool).await?;
    let mut results: Vec<Value> = Vec::new();
    let mut members_cache: HashMap<String, Vec<(String, String, String)>> = HashMap::new();
    let mut pending: Vec<(String, String, String, DateTime<Utc>, DateTime<Utc>, String)> =
        Vec::new();

    for row in rows {
        let label = row.values.get("title").cloned().unwrap_or_default();
        let fail = |code: &str, params: Value| {
            json!({
                "row": row.row,
                "action": "error",
                "label": label,
                "messages": [{ "code": code, "params": params }],
            })
        };

        let Some(kind) = kind.as_ref() else {
            results.push(fail("duty-officer.noKind", json!({})));
            continue;
        };
        let uid = row.values.get("uid").cloned().unwrap_or_default();
        let from = calendar_time(row.values.get("from").map(String::as_str).unwrap_or(""));
        let to = calendar_time(row.values.get("to").map(String::as_str).unwrap_or(""));
        let notes = row.values.get("notes").cloned().unwrap_or_default();
        let (Some(from), Some(to)) = (from, to) else {
            results.push(fail("imports.invalidDate", json!({})));
            continue;
        };
        if to <= from || uid.is_empty() {
            results.push(fail("imports.invalidDate", json!({})));
            continue;
        }
        let date = berlin_date(from);
        if !members_cache.contains_key(&date) {
            members_cache.insert(date.clone(), members_on(pool, &date).await?);
        }
        let members = members_cache.get(&date).cloned().unwrap_or_default();
        let matches = match_person(&label, &members);
        if matches.len() != 1 {
            let code = if matches.is_empty() {
                "duty-officer.unknownPerson"
            } else {
                "duty-officer.ambiguousPerson"
            };
            results.push(fail(code, json!({ "title": label })));
            continue;
        }
        let person_id = matches[0].0.clone();

        let existing = sqlx::query(
            r#"select id, person_id, kind, "from", "to", notes
               from duty_officer.duty_assignment where external_uid = $1"#,
        )
        .bind(&uid)
        .fetch_optional(pool)
        .await
        .map_err(|_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;

        match existing {
            None => {
                pending.push((
                    uid,
                    person_id,
                    kind.clone(),
                    from,
                    to,
                    notes,
                ));
                results.push(json!({
                    "row": row.row,
                    "action": "create",
                    "label": label,
                    "messages": [],
                }));
            }
            Some(ex) => {
                let ex_person: String = ex.get("person_id");
                let ex_from: DateTime<Utc> = ex.get("from");
                let ex_to: DateTime<Utc> = ex.get("to");
                let ex_notes: String = ex.get("notes");
                let use_kind: String = ex.get("kind");
                let changed = ex_person != person_id
                    || ex_from != from
                    || ex_to != to
                    || ex_notes != notes;
                if changed {
                    pending.push((uid, person_id, use_kind, from, to, notes));
                }
                results.push(json!({
                    "row": row.row,
                    "action": if changed { "update" } else { "unchanged" },
                    "label": label,
                    "messages": [],
                }));
            }
        }
    }

    let mut touched_ids: Vec<Uuid> = Vec::new();
    if !input.dry_run {
        // Nest HistorySubscriber on flush (`DutyAssignmentEntity`) + `duty.changed`.
        let actor = HistoryActor::from(&input.user);
        let mut tx = pool
            .begin()
            .await
            .map_err(|_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;
        for (uid, person_id, kind, from, to, notes) in pending {
            let existing: Option<Uuid> = sqlx::query_scalar(
                r#"select id from duty_officer.duty_assignment where external_uid = $1"#,
            )
            .bind(&uid)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;
            if let Some(id) = existing {
                let before = history::load_fields(&mut *tx, DUTY_ENTITY, id, &[], &[])
                    .await
                    .map_err(|_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal"))?
                    .unwrap_or_default();
                sqlx::query(
                    r#"update duty_officer.duty_assignment
                       set person_id = $2, kind = $3, "from" = $4, "to" = $5, notes = $6
                       where id = $1"#,
                )
                .bind(id)
                .bind(&person_id)
                .bind(&kind)
                .bind(from)
                .bind(to)
                .bind(&notes)
                .execute(&mut *tx)
                .await
                .map_err(|_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;
                if history::record_updated(&mut *tx, &actor, DUTY_ENTITY, id, None, &before, &[])
                    .await
                    .map_err(|_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal"))?
                {
                    history::bump_version(&mut *tx, DUTY_ENTITY, id)
                        .await
                        .map_err(|_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;
                }
                touched_ids.push(id);
            } else {
                let id = Uuid::now_v7();
                sqlx::query(
                    r#"insert into duty_officer.duty_assignment
                       (id, person_id, kind, "from", "to", notes, external_uid, version)
                       values ($1, $2, $3, $4, $5, $6, $7, 1)"#,
                )
                .bind(id)
                .bind(&person_id)
                .bind(&kind)
                .bind(from)
                .bind(to)
                .bind(&notes)
                .bind(&uid)
                .execute(&mut *tx)
                .await
                .map_err(|_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;
                history::record_created(&mut *tx, &actor, DUTY_ENTITY, id, None, &[])
                    .await
                    .map_err(|_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;
                touched_ids.push(id);
            }
        }
        tx.commit()
            .await
            .map_err(|_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;
        if !touched_ids.is_empty() {
            if let Ok(rows) = sqlx::query(
                r#"select id, person_id, kind, "from", "to", notes, external_uid, version
                   from duty_officer.duty_assignment where id = any($1)"#,
            )
            .bind(&touched_ids)
            .fetch_all(pool)
            .await
            {
                crate::duty_events::publish_changed_for_pool(pool, &rows).await;
            }
        }
    }

    Ok(ImportRunResult::from_row_actions(input.dry_run, results))
}
