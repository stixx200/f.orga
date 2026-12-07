//! MP-Feuer person describe + erasure (Nest `RunPersonData`).

use forga_core::person_data::{
    self, AnonymizeContext, ANONYMIZED_NAME, DescribeContext, ErasureArea, ErasureAreaInput, ErasureContext,
    ErasureOutcome, LocalizedText, PersonDataBlock, PersonDataSection,
};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

const PROFILES_JSON: &str = include_str!("../../forga-core/src/import_profiles.json");

fn name_words(name: &str) -> Vec<String> {
    name.to_lowercase()
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| w.len() > 1)
        .map(str::to_string)
        .collect()
}

fn hits(text: &str, words: &[String]) -> bool {
    let lower = text.to_lowercase();
    words.iter().all(|w| lower.contains(w))
}

fn profile_name(profile: &str, ctx: &DescribeContext) -> String {
    let Ok(catalog) = serde_json::from_str::<Vec<Value>>(PROFILES_JSON) else {
        return ctx.t("Datenbereich", "Data area");
    };
    catalog
        .iter()
        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(profile))
        .and_then(|p| p.get("name"))
        .map(|name| {
            name.get(ctx.language.as_str())
                .or_else(|| name.get("de"))
                .and_then(|v| v.as_str())
                .unwrap_or(profile)
                .to_string()
        })
        .unwrap_or_else(|| ctx.t("Datenbereich", "Data area"))
}

struct MatchSet {
    dataset_id: Uuid,
    run_created_at: chrono::DateTime<chrono::Utc>,
    profile: String,
    results: Vec<Value>,
    rows: Vec<Value>,
}

async fn matches(pool: &PgPool, person_name: &str) -> Result<Vec<MatchSet>, sqlx::Error> {
    let words = name_words(person_name);
    if words.is_empty() {
        return Ok(vec![]);
    }
    let datasets = sqlx::query(
        r#"select d.id, d.profile, d.results, d.rows, r.created_at
           from mp_feuer.run_dataset d
           join mp_feuer.run r on r.id = d.run_id
           order by d.position asc"#,
    )
    .fetch_all(pool)
    .await?;
    let mut out = Vec::new();
    for d in datasets {
        let results_val: Option<Value> = d.get("results");
        let rows_val: Option<Value> = d.get("rows");
        let results: Vec<Value> = results_val
            .as_ref()
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter(|r| hits(r.get("label").and_then(|v| v.as_str()).unwrap_or(""), &words))
            .cloned()
            .collect();
        let rows: Vec<Value> = rows_val
            .as_ref()
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter(|r| {
                let text = r
                    .get("values")
                    .and_then(|v| v.as_object())
                    .map(|obj| {
                        obj.values()
                            .filter_map(|v| v.as_str())
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                hits(&text, &words)
            })
            .cloned()
            .collect();
        if results.is_empty() && rows.is_empty() {
            continue;
        }
        out.push(MatchSet {
            dataset_id: d.get("id"),
            run_created_at: d.get("created_at"),
            profile: d.get("profile"),
            results,
            rows,
        });
    }
    Ok(out)
}

async fn describe_person(pool: PgPool, person_id: String, ctx: DescribeContext) -> Result<Vec<PersonDataSection>, sqlx::Error> {
    let name = ctx.person(Some(&person_id)).await;
    let found = matches(&pool, &name).await?;
    if found.is_empty() {
        return Ok(vec![]);
    }
    let action = |a: &str| match a {
        "create" => ctx.t("angelegt", "created"),
        "update" => ctx.t("aktualisiert", "updated"),
        "unchanged" => ctx.t("unverändert", "unchanged"),
        "error" => ctx.t("nicht übernommen (Fehler)", "not taken over (error)"),
        _ => a.to_string(),
    };
    let mut rows = Vec::new();
    for m in &found {
        let run = ctx.date_of(m.run_created_at);
        for r in &m.results {
            let messages = r.get("messages").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
            let content = format!(
                "{}, {}",
                action(r.get("action").and_then(|v| v.as_str()).unwrap_or("")),
                if messages == 1 {
                    ctx.t("1 Hinweis im Bericht", "1 note in the report")
                } else {
                    ctx.t(
                        &format!("{messages} Hinweise im Bericht"),
                        &format!("{messages} notes in the report"),
                    )
                }
            );
            rows.push(vec![
                run.clone(),
                profile_name(&m.profile, &ctx),
                ctx.number(r.get("row").and_then(|v| v.as_f64()).unwrap_or(0.0), None),
                content,
            ]);
        }
        if !m.rows.is_empty() {
            rows.push(vec![
                run,
                profile_name(&m.profile, &ctx),
                ctx.number(m.rows.len() as f64, None),
                ctx.t(
                    "Zeilen aus den Transferdateien, gelöscht nach der Übernahme, spätestens nach 7 Tagen",
                    "rows of the transfer files, deleted after the apply, at the latest after 7 days",
                ),
            ]);
        }
    }
    Ok(vec![PersonDataSection {
        key: "mp-feuer".into(),
        title: ctx.t("Datenübernahme aus MP-Feuer", "Data transfer from MP-Feuer"),
        activity: "mp-feuer.transfer".into(),
        categories: vec![ctx.t(
            "Daten aus MP-Feuer (Name und übernommene Angaben)",
            "Data from MP-Feuer (name and transferred details)",
        )],
        health: false,
        blocks: vec![PersonDataBlock::Table {
            title: Some(ctx.t(
                "Zeilen mit Ihrem Namen in Datenübernahmen",
                "Rows with your name in data transfers",
            )),
            columns: vec![
                ctx.t("Lauf vom", "Run of"),
                ctx.t("Bereich", "Area"),
                ctx.t("Zeile bzw. Anzahl", "Row or number"),
                ctx.t("Inhalt", "Content"),
            ],
            rows,
            summary: vec![],
        }],
        records: vec![],
        labels: vec![],
    }])
}

async fn anonymize_mp(pool: &PgPool, person_ids: &[String], ctx: &AnonymizeContext) -> Result<(), sqlx::Error> {
    for person in ctx.persons.iter().filter(|p| person_ids.contains(&p.id)) {
        let name = format!("{} {}", person.first_name, person.last_name);
        let found = matches(pool, &name).await?;
        for m in found {
            let stored = sqlx::query("select results, rows from mp_feuer.run_dataset where id = $1")
                .bind(m.dataset_id)
                .fetch_one(pool)
                .await?;
            let results: Option<Value> = stored.get("results");
            let rows: Option<Value> = stored.get("rows");
            let matched_keys: std::collections::HashSet<(Option<i64>, String)> = m
                .results
                .iter()
                .map(|r| {
                    (
                        r.get("row").and_then(|v| v.as_i64()),
                        r.get("label").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    )
                })
                .collect();
            let new_results = results
                .as_ref()
                .and_then(|v| v.as_array())
                .map(|arr| {
                    Value::Array(
                        arr.iter()
                            .map(|r| {
                                let key = (
                                    r.get("row").and_then(|v| v.as_i64()),
                                    r.get("label").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                                );
                                if matched_keys.contains(&key) {
                                    let mut obj = r.as_object().cloned().unwrap_or_default();
                                    obj.insert("label".into(), json!(ANONYMIZED_NAME));
                                    Value::Object(obj)
                                } else {
                                    r.clone()
                                }
                            })
                            .collect(),
                    )
                })
                .unwrap_or(Value::Null);
            let removed: std::collections::HashSet<String> =
                m.rows.iter().map(|r| serde_json::to_string(r).unwrap_or_default()).collect();
            let new_rows = if removed.is_empty() {
                rows.clone().unwrap_or(Value::Null)
            } else {
                rows.as_ref()
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        Value::Array(
                            arr.iter()
                                .filter(|r| !removed.contains(&serde_json::to_string(r).unwrap_or_default()))
                                .cloned()
                                .collect(),
                        )
                    })
                    .unwrap_or(Value::Null)
            };
            sqlx::query("update mp_feuer.run_dataset set results = $2, rows = $3 where id = $1")
                .bind(m.dataset_id)
                .bind(&new_results)
                .bind(&new_rows)
                .execute(pool)
                .await?;
        }
    }
    let mappings: Vec<Uuid> = sqlx::query_scalar("select id from mp_feuer.mapping where key = any($1)")
        .bind(person_ids)
        .fetch_all(pool)
        .await?;
    if !mappings.is_empty() {
        let ids: Vec<String> = mappings.iter().map(ToString::to_string).collect();
        sqlx::query("delete from core.history where entity = 'mp_feuer.mapping' and entity_id = any($1)")
            .bind(&ids)
            .execute(pool)
            .await?;
        sqlx::query("delete from mp_feuer.mapping where id = any($1)")
            .bind(&mappings)
            .execute(pool)
            .await?;
    }
    Ok(())
}

async fn erasure(pool: PgPool, person_id: String, _ctx: ErasureContext) -> Result<Vec<ErasureAreaInput>, sqlx::Error> {
    let person = sqlx::query("select first_name, last_name from masterdata.person where id::text = $1")
        .bind(&person_id)
        .fetch_optional(&pool)
        .await?;
    let found = if let Some(p) = person {
        let name = format!("{} {}", p.get::<String, _>("first_name"), p.get::<String, _>("last_name"));
        matches(&pool, &name).await?
    } else {
        vec![]
    };
    let rows = found.iter().map(|m| m.results.len() + m.rows.len()).sum::<usize>() as i64;
    let mappings: i64 = sqlx::query_scalar("select count(*) from mp_feuer.mapping where key = $1")
        .bind(&person_id)
        .fetch_one(&pool)
        .await?;
    if rows == 0 && mappings == 0 {
        return Ok(vec![]);
    }
    let mut parts_de = Vec::new();
    let mut parts_en = Vec::new();
    if rows > 0 {
        parts_de.push(format!("{rows} {} mit dem Namen", if rows == 1 { "Zeile" } else { "Zeilen" }));
        parts_en.push(format!("{rows} {} with the name", if rows == 1 { "row" } else { "rows" }));
    }
    if mappings > 0 {
        parts_de.push(format!(
            "{mappings} gemerkte {}",
            if mappings == 1 { "Zuordnung" } else { "Zuordnungen" }
        ));
        parts_en.push(format!(
            "{mappings} remembered {}",
            if mappings == 1 { "mapping" } else { "mappings" }
        ));
    }
    Ok(vec![ErasureAreaInput {
        key: "mp-feuer.transfer".into(),
        title: LocalizedText::new("Datenübernahme aus MP-Feuer", "Data transfer from MP-Feuer"),
        data: LocalizedText::new(parts_de.join(", "), parts_en.join(", ")),
        count: rows + mappings,
        outcome: ErasureOutcome::Anonymize,
        keep_until: None,
        reason: Some(LocalizedText::new(
            "Laufberichte bleiben mit „N. N.“; Zeilen der Transferdateien und Zuordnungen werden gelöscht",
            "Run reports stay with \"N. N.\"; rows of the transfer files and mappings are deleted",
        )),
        identity: false,
    }])
}

async fn erase(pool: PgPool, person_id: String, _areas: Vec<ErasureArea>, ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    anonymize_mp(&pool, &[person_id], &ctx).await
}

async fn anonymize(pool: PgPool, person_ids: Vec<String>, ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    anonymize_mp(&pool, &person_ids, &ctx).await
}

pub fn register_person_data() {
    person_data::register("mp-feuer")
        .describe(describe_person)
        .erasure(erasure)
        .erase(erase)
        .anonymize(anonymize)
        .finish();
}
