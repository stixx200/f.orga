//! Clothing person describe + erasure (Nest `ClothingData`).

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use forga_core::person_data::{
    self, AnonymizeContext, DescribeContext, ErasureArea, ErasureAreaInput, ErasureContext, ErasureOutcome,
    LocalizedText, PersonDataBlock, PersonDataRecords, PersonDataSection,
};
use serde_json::Value;
use sqlx::{PgPool, Row};
use uuid::Uuid;

async fn article_names(pool: &PgPool, ctx: &DescribeContext) -> Result<BTreeMap<String, String>, sqlx::Error> {
    Ok(sqlx::query("select key, name from clothing.article")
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

async fn describe_person(pool: PgPool, person_id: String, ctx: DescribeContext) -> Result<Vec<PersonDataSection>, sqlx::Error> {
    let issues = sqlx::query(
        r#"select id::text as id, kind, date, article_key, inventory_number, size, quantity, notes,
                  cancel_reason, cancelled_at, laundry, retire, recorded_at
           from clothing.issue
           where person_id = $1
           order by date desc, recorded_at desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    let held = sqlx::query(
        r#"select id::text as id, article_key, inventory_number, size, issued_on
           from clothing.item
           where holder_id = $1
           order by inventory_number"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    let profile = sqlx::query("select id::text as id, sizes from clothing.size_profile where person_id = $1")
        .bind(&person_id)
        .fetch_optional(&pool)
        .await?;
    let sizes: Vec<(String, String)> = profile
        .as_ref()
        .and_then(|p| {
            let sizes: Value = p.get("sizes");
            Some(
                sizes
                    .as_object()?
                    .iter()
                    .filter_map(|(k, v)| v.as_str().filter(|s| !s.is_empty()).map(|s| (k.clone(), s.to_string())))
                    .collect(),
            )
        })
        .unwrap_or_default();

    if issues.is_empty() && held.is_empty() && sizes.is_empty() {
        return Ok(vec![]);
    }

    let names = article_names(&pool, &ctx).await?;
    let article = |key: &str| names.get(key).cloned().unwrap_or_else(|| ctx.t("Artikel", "Article"));

    let mut blocks = Vec::new();
    if !held.is_empty() {
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Bei Ihnen ausgegebene Stücke", "Pieces issued to you")),
            columns: vec![
                ctx.t("Artikel", "Article"),
                ctx.t("Inventarnummer", "Inventory number"),
                ctx.t("Größe", "Size"),
                ctx.t("Ausgegeben am", "Issued on"),
            ],
            rows: held
                .iter()
                .map(|i| {
                    vec![
                        article(&i.get::<String, _>("article_key")),
                        i.get("inventory_number"),
                        ctx.value(i.get::<Option<String>, _>("size").as_deref()),
                        ctx.date(i.get::<Option<String>, _>("issued_on").as_deref()),
                    ]
                })
                .collect(),
            summary: vec![],
        });
    }
    if !issues.is_empty() {
        let mut rows = Vec::new();
        for e in &issues {
            let cancelled_at: Option<DateTime<Utc>> = e.get("cancelled_at");
            let mut action = vec![if e.get::<String, _>("kind") == "issue" {
                ctx.t("Ausgabe", "issue")
            } else {
                ctx.t("Rücknahme", "return")
            }];
            if e.get::<String, _>("kind") == "return" && e.get::<bool, _>("retire") {
                action.push(ctx.t("ausgesondert", "retired"));
            }
            if e.get::<String, _>("kind") == "return" && e.get::<bool, _>("laundry") {
                action.push(ctx.t("zur Wäsche", "to the laundry"));
            }
            if let Some(at) = cancelled_at {
                action.push(ctx.t(
                    &format!("storniert am {}", ctx.date_of(at)),
                    &format!("cancelled on {}", ctx.date_of(at)),
                ));
            }
            let remark = [
                e.get::<Option<String>, _>("notes").filter(|s| !s.is_empty()),
                e.get::<Option<String>, _>("cancel_reason").filter(|s| !s.is_empty()).map(|r| {
                    ctx.t(
                        &format!("Grund der Stornierung: {r}"),
                        &format!("reason of the cancellation: {r}"),
                    )
                }),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("; ");
            rows.push(vec![
                ctx.date(Some(&e.get::<String, _>("date"))),
                action.join(", "),
                article(&e.get::<String, _>("article_key")),
                ctx.value(e.get::<Option<String>, _>("inventory_number").as_deref()),
                ctx.value(e.get::<Option<String>, _>("size").as_deref()),
                ctx.number(e.get::<i32, _>("quantity") as f64, None),
                if remark.is_empty() { "–".into() } else { remark },
            ]);
        }
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Ausgaben und Rücknahmen", "Issues and returns")),
            columns: vec![
                ctx.t("Datum", "Date"),
                ctx.t("Vorgang", "Action"),
                ctx.t("Artikel", "Article"),
                ctx.t("Inventarnummer", "Inventory number"),
                ctx.t("Größe", "Size"),
                ctx.t("Menge", "Quantity"),
                ctx.t("Bemerkung", "Remark"),
            ],
            rows,
            summary: vec![],
        });
    }
    if !sizes.is_empty() {
        blocks.push(PersonDataBlock::Fields {
            title: Some(ctx.t("Ihre Größen", "Your sizes")),
            rows: sizes.into_iter().map(|(k, v)| (article(&k), v)).collect(),
        });
    }

    let records = match profile {
        Some(p) => vec![PersonDataRecords {
            entity: "clothing.size_profile".into(),
            ids: vec![p.get("id")],
            label: Some(ctx.t("Größen", "Sizes")),
        }],
        None => vec![],
    };

    Ok(vec![PersonDataSection {
        key: "clothing".into(),
        title: ctx.t("Kleiderkammer", "Clothing store"),
        activity: "clothing.issues".into(),
        categories: vec![
            ctx.t("Ausgegebene Schutzausrüstung", "Issued protective equipment"),
            ctx.t("Größen", "Sizes"),
        ],
        health: false,
        blocks,
        records,
        labels: vec![],
    }])
}

async fn anonymize_clothing(pool: &PgPool, person_ids: &[String]) -> Result<(), sqlx::Error> {
    let profiles: Vec<Uuid> = sqlx::query_scalar("select id from clothing.size_profile where person_id = any($1)")
        .bind(person_ids)
        .fetch_all(pool)
        .await?;
    if !profiles.is_empty() {
        let ids: Vec<String> = profiles.iter().map(ToString::to_string).collect();
        sqlx::query("delete from core.history where entity = 'clothing.size_profile' and entity_id = any($1)")
            .bind(&ids)
            .execute(pool)
            .await?;
        sqlx::query("delete from clothing.size_profile where person_id = any($1)")
            .bind(person_ids)
            .execute(pool)
            .await?;
    }
    let issues: Vec<Uuid> = sqlx::query_scalar("select id from clothing.issue where person_id = any($1)")
        .bind(person_ids)
        .fetch_all(pool)
        .await?;
    if !issues.is_empty() {
        let ids: Vec<String> = issues.iter().map(ToString::to_string).collect();
        sqlx::query("delete from core.history where entity = 'clothing.issue' and entity_id = any($1)")
            .bind(&ids)
            .execute(pool)
            .await?;
        sqlx::query("update clothing.issue set notes = '', cancel_reason = '' where person_id = any($1)")
            .bind(person_ids)
            .execute(pool)
            .await?;
    }
    Ok(())
}

async fn erasure(pool: PgPool, person_id: String, _ctx: ErasureContext) -> Result<Vec<ErasureAreaInput>, sqlx::Error> {
    let mut areas = Vec::new();
    let profile_sizes: Option<Value> = sqlx::query_scalar("select sizes from clothing.size_profile where person_id = $1")
        .bind(&person_id)
        .fetch_optional(&pool)
        .await?;
    if profile_sizes.as_ref().and_then(|v| v.as_object()).is_some_and(|o| !o.is_empty()) {
        areas.push(ErasureAreaInput {
            key: "clothing.sizes".into(),
            title: LocalizedText::new("Kleiderkammer", "Clothing store"),
            data: LocalizedText::new("Größen", "Sizes"),
            count: 1,
            outcome: ErasureOutcome::Delete,
            keep_until: None,
            reason: None,
            identity: false,
        });
    }
    let issues: i64 = sqlx::query_scalar("select count(*) from clothing.issue where person_id = $1")
        .bind(&person_id)
        .fetch_one(&pool)
        .await?;
    if issues > 0 {
        let held: i64 = sqlx::query_scalar(
            "select count(*) from clothing.item where holder_id = $1 and status = 'issued'",
        )
        .bind(&person_id)
        .fetch_one(&pool)
        .await?;
        areas.push(ErasureAreaInput {
            key: "clothing.issues".into(),
            title: LocalizedText::new("Kleiderkammer", "Clothing store"),
            data: LocalizedText::new(
                format!(
                    "{issues} {}",
                    if issues == 1 {
                        "Ausgabe oder Rücknahme"
                    } else {
                        "Ausgaben und Rücknahmen"
                    }
                ),
                format!(
                    "{issues} {}",
                    if issues == 1 {
                        "issue or return"
                    } else {
                        "issues and returns"
                    }
                ),
            ),
            count: issues,
            outcome: if held > 0 {
                ErasureOutcome::Keep
            } else {
                ErasureOutcome::Anonymize
            },
            keep_until: None,
            reason: Some(if held > 0 {
                LocalizedText::new(
                    format!(
                        "{held} {} noch ausgegeben: bis zur Rückgabe",
                        if held == 1 { "Stück ist" } else { "Stücke sind" }
                    ),
                    format!(
                        "{held} {} still issued: until returned",
                        if held == 1 { "piece is" } else { "pieces are" }
                    ),
                )
            } else {
                LocalizedText::new(
                    "Ausgaben bleiben für den Bestand, ohne Notizen und Stornogründe",
                    "Issues stay for the stock, without notes and cancel reasons",
                )
            }),
            identity: false,
        });
    }
    Ok(areas)
}

async fn erase(pool: PgPool, person_id: String, areas: Vec<ErasureArea>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    let keys: std::collections::HashSet<_> = areas.iter().map(|a| a.key.as_str()).collect();
    if keys.contains("clothing.sizes") {
        let profile: Option<Uuid> = sqlx::query_scalar("select id from clothing.size_profile where person_id = $1")
            .bind(&person_id)
            .fetch_optional(&pool)
            .await?;
        if let Some(id) = profile {
            sqlx::query("delete from core.history where entity = 'clothing.size_profile' and entity_id = $1")
                .bind(id.to_string())
                .execute(&pool)
                .await?;
            sqlx::query("delete from clothing.size_profile where id = $1")
                .bind(id)
                .execute(&pool)
                .await?;
        }
    }
    if keys.contains("clothing.issues") {
        let issues: Vec<Uuid> = sqlx::query_scalar("select id from clothing.issue where person_id = $1")
            .bind(&person_id)
            .fetch_all(&pool)
            .await?;
        if !issues.is_empty() {
            let ids: Vec<String> = issues.iter().map(ToString::to_string).collect();
            sqlx::query("delete from core.history where entity = 'clothing.issue' and entity_id = any($1)")
                .bind(&ids)
                .execute(&pool)
                .await?;
        }
        sqlx::query("update clothing.issue set notes = '', cancel_reason = '' where person_id = $1")
            .bind(&person_id)
            .execute(&pool)
            .await?;
    }
    Ok(())
}

async fn anonymize(pool: PgPool, person_ids: Vec<String>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    anonymize_clothing(&pool, &person_ids).await
}

pub fn register_person_data() {
    person_data::register("clothing")
        .describe(describe_person)
        .erasure(erasure)
        .erase(erase)
        .anonymize(anonymize)
        .finish();
}
