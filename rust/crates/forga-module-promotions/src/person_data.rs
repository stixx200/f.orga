//! Promotions person describe + erasure (Nest `PromotionsData`).

use std::collections::{HashMap, HashSet};

use forga_core::person_data::{
    self, AnonymizeContext, DescribeContext, ErasureArea, ErasureAreaInput, ErasureContext, ErasureOutcome,
    LocalizedText, PersonDataBlock, PersonDataRecords, PersonDataSection,
};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

/// Nest promotions list entries use "N." (not "N. N.") for first/last name.
const LIST_ANONYMIZED: &str = "N.";

async fn rank_names(pool: &PgPool, ctx: &DescribeContext) -> Result<HashMap<String, String>, sqlx::Error> {
    Ok(sqlx::query("select key, name from masterdata.catalog_entry where kind = 'rank'")
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|r| {
            let key: String = r.get("key");
            let name: Value = r.get("name");
            let label = name
                .get(ctx.language.as_str())
                .or_else(|| name.get("de"))
                .and_then(|v| v.as_str())
                .unwrap_or(&key)
                .to_string();
            (key, label)
        })
        .collect())
}

fn rank_label(ranks: &HashMap<String, String>, key: Option<&str>, ctx: &DescribeContext) -> String {
    match key {
        None | Some("") => "–".into(),
        Some(k) => ranks
            .get(k)
            .cloned()
            .unwrap_or_else(|| ctx.t("Dienstgrad (nicht mehr im Katalog)", "rank (no longer in the catalog)")),
    }
}

fn anonymize_entry(entry: &Value, ids: &HashSet<String>) -> Value {
    let Some(obj) = entry.as_object() else {
        return entry.clone();
    };
    let Some(pid) = obj.get("personId").and_then(|v| v.as_str()) else {
        return entry.clone();
    };
    if !ids.contains(pid) {
        return entry.clone();
    }
    let mut out = obj.clone();
    out.insert("firstName".into(), json!(LIST_ANONYMIZED));
    out.insert("lastName".into(), json!(LIST_ANONYMIZED));
    out.insert("comment".into(), json!(""));
    Value::Object(out)
}

fn redact_entries_value(value: &Value, ids: &HashSet<String>) -> Value {
    match value {
        Value::Array(arr) => Value::Array(arr.iter().map(|e| anonymize_entry(e, ids)).collect()),
        Value::String(s) if s.starts_with('[') => {
            if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                let redacted = redact_entries_value(&parsed, ids);
                json!(redacted.to_string())
            } else {
                value.clone()
            }
        }
        _ => value.clone(),
    }
}

async fn anonymize_entries(pool: &PgPool, person_ids: &[String]) -> Result<(), sqlx::Error> {
    let ids: HashSet<String> = person_ids.iter().cloned().collect();
    let lists = sqlx::query("select id, entries from promotions.promotion_list")
        .fetch_all(pool)
        .await?;
    let mut changed = Vec::new();
    for list in &lists {
        let entries: Value = list.get("entries");
        let Some(arr) = entries.as_array() else { continue };
        if !arr.iter().any(|e| e.get("personId").and_then(|v| v.as_str()).is_some_and(|id| ids.contains(id))) {
            continue;
        }
        let new_entries = Value::Array(arr.iter().map(|e| anonymize_entry(e, &ids)).collect());
        let id: Uuid = list.get("id");
        sqlx::query("update promotions.promotion_list set entries = $2 where id = $1")
            .bind(id)
            .bind(&new_entries)
            .execute(pool)
            .await?;
        changed.push(id.to_string());
    }
    if changed.is_empty() {
        return Ok(());
    }
    let history = sqlx::query(
        r#"select id, changes from core.history
           where entity = 'promotions.promotion_list' and entity_id = any($1)"#,
    )
    .bind(&changed)
    .fetch_all(pool)
    .await?;
    for h in history {
        let id: Uuid = h.get("id");
        let mut changes: Value = h.get("changes");
        let Some(entries) = changes.get("entries").cloned() else { continue };
        let old = entries.get("old").cloned().unwrap_or(Value::Null);
        let new = entries.get("new").cloned().unwrap_or(Value::Null);
        if let Some(obj) = changes.as_object_mut() {
            obj.insert(
                "entries".into(),
                json!({
                    "old": redact_entries_value(&old, &ids),
                    "new": redact_entries_value(&new, &ids),
                }),
            );
        }
        sqlx::query("update core.history set changes = $2 where id = $1")
            .bind(id)
            .bind(&changes)
            .execute(pool)
            .await?;
    }
    Ok(())
}

async fn describe_person(pool: PgPool, person_id: String, ctx: DescribeContext) -> Result<Vec<PersonDataSection>, sqlx::Error> {
    let exclusions = sqlx::query(
        r#"select id::text as id, "from", until, target_rank, reason
           from promotions.exclusion
           where person_id = $1
           order by "from" desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    let lists = sqlx::query(
        r#"select id::text as id, title, reference_date, status, entries
           from promotions.promotion_list
           order by reference_date desc"#,
    )
    .fetch_all(&pool)
    .await?;
    let own_lists: Vec<_> = lists
        .iter()
        .filter(|l| {
            l.get::<Value, _>("entries")
                .as_array()
                .into_iter()
                .flatten()
                .any(|e| e.get("personId").and_then(|v| v.as_str()) == Some(person_id.as_str()))
        })
        .collect();
    if exclusions.is_empty() && own_lists.is_empty() {
        return Ok(vec![]);
    }

    let ranks = rank_names(&pool, &ctx).await?;
    let statuses = |s: &str| match s {
        "draft" => ctx.t("in Vorbereitung", "draft"),
        "decided" => ctx.t("beschlossen", "decided"),
        "executed" => ctx.t("vollzogen", "executed"),
        _ => s.to_string(),
    };
    let decisions = |d: &str| match d {
        "promote" => ctx.t("befördern", "promote"),
        "defer" => ctx.t("zurückstellen", "defer"),
        "reject" => ctx.t("nicht befördern", "do not promote"),
        _ => d.to_string(),
    };
    let states = |s: &str| match s {
        "fulfilled" => ctx.t("Voraussetzungen erfüllt", "conditions met"),
        "preview" => ctx.t("Voraussetzungen bald erfüllt", "conditions met soon"),
        "missing" => ctx.t("Voraussetzungen fehlen", "conditions missing"),
        "excluded" => ctx.t("ausgeschlossen", "excluded"),
        "manual" => ctx.t("außerhalb der Regeln aufgenommen", "added outside the rules"),
        _ => s.to_string(),
    };

    let mut blocks = Vec::new();
    if !exclusions.is_empty() {
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Ausschlüsse von Beförderungen", "Exclusions from promotions")),
            columns: vec![
                ctx.t("Von", "From"),
                ctx.t("Bis", "Until"),
                ctx.t("Gilt für", "Applies to"),
                ctx.t("Grund", "Reason"),
            ],
            rows: exclusions
                .iter()
                .map(|e| {
                    vec![
                        ctx.date(Some(&e.get::<String, _>("from"))),
                        e.get::<Option<String>, _>("until")
                            .map(|u| ctx.date(Some(&u)))
                            .unwrap_or_else(|| ctx.t("bis zur Aufhebung", "until lifted")),
                        e.get::<Option<String>, _>("target_rank")
                            .map(|r| rank_label(&ranks, Some(&r), &ctx))
                            .unwrap_or_else(|| ctx.t("alle Beförderungen", "all promotions")),
                        {
                            let reason: String = e.get("reason");
                            ctx.value(Some(reason.as_str()).filter(|s| !s.is_empty()))
                        },
                    ]
                })
                .collect(),
            summary: vec![],
        });
    }
    if !own_lists.is_empty() {
        let mut rows = Vec::new();
        for l in &own_lists {
            let entries = l.get::<Value, _>("entries");
            for e in entries.as_array().into_iter().flatten() {
                if e.get("personId").and_then(|v| v.as_str()) != Some(person_id.as_str()) {
                    continue;
                }
                rows.push(vec![
                    l.get("title"),
                    ctx.date(Some(&l.get::<String, _>("reference_date"))),
                    statuses(&l.get::<String, _>("status")),
                    rank_label(&ranks, e.get("rank").and_then(|v| v.as_str()), &ctx),
                    rank_label(&ranks, e.get("targetRank").and_then(|v| v.as_str()), &ctx),
                    format!(
                        "{} ({})",
                        decisions(e.get("decision").and_then(|v| v.as_str()).unwrap_or("")),
                        states(e.get("state").and_then(|v| v.as_str()).unwrap_or(""))
                    ),
                    ctx.value(e.get("comment").and_then(|v| v.as_str())),
                ]);
            }
        }
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Einträge in Beförderungslisten", "Entries in promotion lists")),
            columns: vec![
                ctx.t("Liste", "List"),
                ctx.t("Stichtag", "Reference date"),
                ctx.t("Stand der Liste", "List status"),
                ctx.t("Dienstgrad", "Rank"),
                ctx.t("Beförderung zum", "Promotion to"),
                ctx.t("Entscheidung", "Decision"),
                ctx.t("Bemerkung", "Comment"),
            ],
            rows,
            summary: vec![],
        });
    }

    Ok(vec![PersonDataSection {
        key: "promotions".into(),
        title: ctx.t("Beförderungen", "Promotions"),
        activity: "promotions.promotions".into(),
        categories: vec![ctx.t(
            "Beförderungen und Ausschlüsse mit Gründen",
            "Promotions and exclusions with reasons",
        )],
        health: false,
        blocks,
        records: vec![PersonDataRecords {
            entity: "promotions.exclusion".into(),
            ids: exclusions.iter().map(|e| e.get("id")).collect(),
            label: Some(ctx.t("Ausschluss", "Exclusion")),
        }],
        labels: vec![],
    }])
}

async fn erasure(pool: PgPool, person_id: String, _ctx: ErasureContext) -> Result<Vec<ErasureAreaInput>, sqlx::Error> {
    let mut areas = Vec::new();
    let exclusions: i64 = sqlx::query_scalar("select count(*) from promotions.exclusion where person_id = $1")
        .bind(&person_id)
        .fetch_one(&pool)
        .await?;
    if exclusions > 0 {
        areas.push(ErasureAreaInput {
            key: "promotions.exclusions".into(),
            title: LocalizedText::new("Beförderungen", "Promotions"),
            data: LocalizedText::new(
                format!(
                    "{exclusions} {} mit Grund",
                    if exclusions == 1 { "Ausschluss" } else { "Ausschlüsse" }
                ),
                format!(
                    "{exclusions} {} with reason",
                    if exclusions == 1 { "exclusion" } else { "exclusions" }
                ),
            ),
            count: exclusions,
            outcome: ErasureOutcome::Delete,
            keep_until: None,
            reason: None,
            identity: false,
        });
    }
    let lists = sqlx::query("select entries from promotions.promotion_list")
        .fetch_all(&pool)
        .await?;
    let list_count = lists
        .iter()
        .filter(|l| {
            l.get::<Value, _>("entries")
                .as_array()
                .into_iter()
                .flatten()
                .any(|e| e.get("personId").and_then(|v| v.as_str()) == Some(person_id.as_str()))
        })
        .count() as i64;
    if list_count > 0 {
        areas.push(ErasureAreaInput {
            key: "promotions.lists".into(),
            title: LocalizedText::new("Beförderungen", "Promotions"),
            data: LocalizedText::new(
                format!(
                    "Einträge in {list_count} {}",
                    if list_count == 1 {
                        "Beförderungsliste"
                    } else {
                        "Beförderungslisten"
                    }
                ),
                format!(
                    "Entries in {list_count} promotion {}",
                    if list_count == 1 { "list" } else { "lists" }
                ),
            ),
            count: list_count,
            outcome: ErasureOutcome::Anonymize,
            keep_until: None,
            reason: Some(LocalizedText::new(
                "Liste bleibt mit „N.“, ohne Kommentar; Dienstgrade stehen bei den Grunddaten",
                "List stays with \"N.\", without comment; ranks are part of the basic data",
            )),
            identity: false,
        });
    }
    Ok(areas)
}

async fn erase(pool: PgPool, person_id: String, areas: Vec<ErasureArea>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    let keys: HashSet<_> = areas.iter().map(|a| a.key.as_str()).collect();
    if keys.contains("promotions.exclusions") {
        let ids: Vec<Uuid> = sqlx::query_scalar("select id from promotions.exclusion where person_id = $1")
            .bind(&person_id)
            .fetch_all(&pool)
            .await?;
        if !ids.is_empty() {
            let id_strs: Vec<String> = ids.iter().map(ToString::to_string).collect();
            sqlx::query("delete from core.history where entity = 'promotions.exclusion' and entity_id = any($1)")
                .bind(&id_strs)
                .execute(&pool)
                .await?;
        }
        sqlx::query("delete from promotions.exclusion where person_id = $1")
            .bind(&person_id)
            .execute(&pool)
            .await?;
    }
    if keys.contains("promotions.lists") {
        anonymize_entries(&pool, &[person_id]).await?;
    }
    Ok(())
}

async fn anonymize(pool: PgPool, person_ids: Vec<String>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    let ids: Vec<Uuid> = sqlx::query_scalar("select id from promotions.exclusion where person_id = any($1)")
        .bind(&person_ids)
        .fetch_all(&pool)
        .await?;
    if !ids.is_empty() {
        sqlx::query("update promotions.exclusion set reason = '' where person_id = any($1)")
            .bind(&person_ids)
            .execute(&pool)
            .await?;
        let id_strs: Vec<String> = ids.iter().map(ToString::to_string).collect();
        sqlx::query("delete from core.history where entity = 'promotions.exclusion' and entity_id = any($1)")
            .bind(&id_strs)
            .execute(&pool)
            .await?;
    }
    anonymize_entries(&pool, &person_ids).await
}

pub fn register_person_data() {
    person_data::register("promotions")
        .describe(describe_person)
        .erasure(erasure)
        .erase(erase)
        .anonymize(anonymize)
        .finish();
}
