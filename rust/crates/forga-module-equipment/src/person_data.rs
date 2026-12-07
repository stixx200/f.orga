//! Equipment person describe + erasure (Nest `EquipmentData` / `EquipmentRetention`).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use forga_core::person_data::{
    self, AnonymizeContext, ANONYMIZED_NAME, DescribeContext, ErasureArea, ErasureAreaInput, ErasureContext,
    ErasureOutcome, LocalizedText, PersonDataBlock, PersonDataRecords, PersonDataSection,
};
use serde_json::Value;
use sqlx::{PgPool, Row};
use uuid::Uuid;

fn item_label(inventory: &str, name: &str) -> String {
    format!("{inventory} {name}").trim().to_string()
}

async fn reported_defect_ids(pool: &PgPool, person_ids: &[String]) -> Result<Vec<Uuid>, sqlx::Error> {
    let users: Vec<String> = sqlx::query_scalar(r#"select id::text from core."user" where person_id = any($1)"#)
        .bind(person_ids)
        .fetch_all(pool)
        .await?;
    if users.is_empty() {
        return Ok(vec![]);
    }
    sqlx::query_scalar("select id from equipment.defect where reported_by_user_id = any($1)")
        .bind(&users)
        .fetch_all(pool)
        .await
}

async fn describe_person(pool: PgPool, person_id: String, ctx: DescribeContext) -> Result<Vec<PersonDataSection>, sqlx::Error> {
    let user_ids: Vec<String> = ctx.own_user_ids.iter().cloned().collect();
    let defects = if user_ids.is_empty() {
        vec![]
    } else {
        sqlx::query(
            r#"select d.id::text as id, d.description, d.status, d.reported_at, d.resolved_at,
                      i.inventory_number, i.name as item_name
               from equipment.defect d
               join equipment.item i on i.id = d.item_id
               where d.reported_by_user_id = any($1)
               order by d.reported_at desc"#,
        )
        .bind(&user_ids)
        .fetch_all(&pool)
        .await?
    };
    let inspections = sqlx::query(
        r#"select insp.id::text as id, insp.date, insp.inspection_key, insp.result, insp.next_due_on,
                  insp.cancelled, insp.qualification_warning, insp.measurements, insp.notes, insp.change_reason,
                  i.inventory_number, i.name as item_name, i.inspection_keys as item_inspections, i.type_key
           from equipment.inspection insp
           join equipment.item i on i.id = insp.item_id
           where insp.inspector_person_id = $1
           order by insp.date desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if defects.is_empty() && inspections.is_empty() {
        return Ok(vec![]);
    }

    let catalog: HashMap<String, String> = match sqlx::query("select key, name from equipment.inspection_type")
        .fetch_all(&pool)
        .await
    {
        Ok(rows) => rows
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
            .collect(),
        Err(_) => HashMap::new(),
    };
    let type_inspections: HashMap<String, Value> = sqlx::query("select key, inspection_keys from equipment.equipment_type")
        .fetch_all(&pool)
        .await?
        .into_iter()
        .map(|r| (r.get("key"), r.get("inspection_keys")))
        .collect();

    let inspection_name = |row: &sqlx::postgres::PgRow| -> String {
        let key: String = row.get("inspection_key");
        let own: Option<Value> = row.get("item_inspections");
        let type_key: Option<String> = row.get("type_key");
        let keys: Vec<String> = own
            .as_ref()
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| {
                        x.as_str()
                            .map(str::to_string)
                            .or_else(|| x.get("key").and_then(|k| k.as_str()).map(str::to_string))
                    })
                    .collect()
            })
            .or_else(|| {
                type_key.as_ref().and_then(|tk| {
                    type_inspections.get(tk).and_then(|v| v.as_array()).map(|a| {
                        a.iter()
                            .filter_map(|x| {
                                x.as_str()
                                    .map(str::to_string)
                                    .or_else(|| x.get("key").and_then(|k| k.as_str()).map(str::to_string))
                            })
                            .collect()
                    })
                })
            })
            .unwrap_or_default();
        if keys.contains(&key) {
            catalog.get(&key).cloned().unwrap_or_else(|| ctx.t("Prüfung", "Inspection"))
        } else {
            ctx.t("Prüfung", "Inspection")
        }
    };

    let results = |r: &str| match r {
        "passed" => ctx.t("bestanden", "passed"),
        "passed-with-defects" => ctx.t("bestanden mit Mängeln", "passed with defects"),
        "failed" => ctx.t("nicht bestanden", "failed"),
        _ => r.to_string(),
    };
    let statuses = |s: &str| match s {
        "reported" => ctx.t("gemeldet", "reported"),
        "in-progress" => ctx.t("in Bearbeitung", "in progress"),
        "fixed" => ctx.t("behoben", "fixed"),
        "retired" => ctx.t("Gerät ausgesondert", "item retired"),
        "withdrawn" => ctx.t("zurückgezogen", "withdrawn"),
        _ => s.to_string(),
    };

    let mut blocks = Vec::new();
    if !defects.is_empty() {
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Von Ihnen gemeldete Mängel", "Defects you reported")),
            columns: vec![
                ctx.t("Gemeldet", "Reported"),
                ctx.t("Gerät", "Item"),
                ctx.t("Beschreibung", "Description"),
                ctx.t("Stand", "Status"),
                ctx.t("Erledigt", "Resolved"),
            ],
            rows: defects
                .iter()
                .map(|d| {
                    let reported_at: DateTime<Utc> = d.get("reported_at");
                    let resolved_at: Option<DateTime<Utc>> = d.get("resolved_at");
                    vec![
                        ctx.date_of(reported_at),
                        item_label(&d.get::<String, _>("inventory_number"), &d.get::<String, _>("item_name")),
                        {
                            let description: String = d.get("description");
                            ctx.value(Some(description.as_str()).filter(|s| !s.is_empty()))
                        },
                        statuses(&d.get::<String, _>("status")),
                        resolved_at.map(|t| ctx.date_of(t)).unwrap_or_else(|| "–".into()),
                    ]
                })
                .collect(),
            summary: vec![],
        });
    }
    if !inspections.is_empty() {
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Von Ihnen durchgeführte Prüfungen", "Inspections you performed")),
            columns: vec![
                ctx.t("Datum", "Date"),
                ctx.t("Gerät", "Item"),
                ctx.t("Prüfung", "Inspection"),
                ctx.t("Ergebnis", "Result"),
                ctx.t("Nächste Prüfung", "Next inspection"),
                ctx.t("Bemerkung", "Remark"),
            ],
            rows: inspections
                .iter()
                .map(|i| {
                    let mut result_parts = vec![results(&i.get::<String, _>("result"))];
                    if i.get::<bool, _>("cancelled") {
                        result_parts.push(ctx.t("storniert", "cancelled"));
                    }
                    if i.get::<bool, _>("qualification_warning") {
                        result_parts.push(ctx.t("Hinweis: Befähigung fehlte", "note: qualification missing"));
                    }
                    let remark = [
                        i.get::<Option<String>, _>("measurements").filter(|s| !s.is_empty()),
                        i.get::<Option<String>, _>("notes").filter(|s| !s.is_empty()),
                        i.get::<Option<String>, _>("change_reason").filter(|s| !s.is_empty()),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join("; ");
                    vec![
                        ctx.date(Some(&i.get::<String, _>("date"))),
                        item_label(&i.get::<String, _>("inventory_number"), &i.get::<String, _>("item_name")),
                        inspection_name(i),
                        result_parts.join(", "),
                        ctx.date(i.get::<Option<String>, _>("next_due_on").as_deref()),
                        if remark.is_empty() { "–".into() } else { remark },
                    ]
                })
                .collect(),
            summary: vec![],
        });
    }

    Ok(vec![PersonDataSection {
        key: "equipment".into(),
        title: ctx.t("Geräte", "Equipment"),
        activity: "equipment.inspections".into(),
        categories: vec![
            ctx.t("Mängelmeldungen", "Defect reports"),
            ctx.t("Durchgeführte Prüfungen", "Inspections performed"),
        ],
        health: false,
        blocks,
        records: vec![
            PersonDataRecords {
                entity: "equipment.defect".into(),
                ids: defects.iter().map(|d| d.get("id")).collect(),
                label: Some(ctx.t("Mangel", "Defect")),
            },
            PersonDataRecords {
                entity: "equipment.inspection".into(),
                ids: inspections.iter().map(|i| i.get("id")).collect(),
                label: Some(ctx.t("Prüfung", "Inspection")),
            },
        ],
        labels: vec![],
    }])
}

async fn anonymize_defects(pool: &PgPool, person_ids: &[String]) -> Result<(), sqlx::Error> {
    let users: Vec<String> = sqlx::query_scalar(r#"select id::text from core."user" where person_id = any($1)"#)
        .bind(person_ids)
        .fetch_all(pool)
        .await?;
    if !users.is_empty() {
        sqlx::query("delete from equipment.recent_bulk_category where user_id = any($1)")
            .bind(&users)
            .execute(pool)
            .await?;
    }
    let defects = reported_defect_ids(pool, person_ids).await?;
    if defects.is_empty() {
        return Ok(());
    }
    sqlx::query("update equipment.defect set reported_by = $2 where id = any($1)")
        .bind(&defects)
        .bind(ANONYMIZED_NAME)
        .execute(pool)
        .await?;
    let ids: Vec<String> = defects.iter().map(ToString::to_string).collect();
    sqlx::query("delete from core.history where entity = 'equipment.defect' and entity_id = any($1)")
        .bind(&ids)
        .execute(pool)
        .await?;
    Ok(())
}

async fn erasure(pool: PgPool, person_id: String, ctx: ErasureContext) -> Result<Vec<ErasureAreaInput>, sqlx::Error> {
    let mut areas = Vec::new();
    let defects = reported_defect_ids(&pool, &[person_id.clone()]).await?;
    if !defects.is_empty() {
        areas.push(ErasureAreaInput {
            key: "equipment.defects".into(),
            title: LocalizedText::new("Geräte", "Equipment"),
            data: LocalizedText::new(
                format!(
                    "{} {}",
                    defects.len(),
                    if defects.len() == 1 {
                        "gemeldeter Mangel"
                    } else {
                        "gemeldete Mängel"
                    }
                ),
                format!(
                    "{} reported {}",
                    defects.len(),
                    if defects.len() == 1 { "defect" } else { "defects" }
                ),
            ),
            count: defects.len() as i64,
            outcome: ErasureOutcome::Anonymize,
            keep_until: None,
            reason: Some(LocalizedText::new(
                "Mangel bleibt, Meldender „N. N.“",
                "Defect stays, reporter \"N. N.\"",
            )),
            identity: false,
        });
    }
    let inspections = sqlx::query(
        r#"select insp.id, i.status, i.retirement
           from equipment.inspection insp
           join equipment.item i on i.id = insp.item_id
           where insp.inspector_person_id = $1"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if !inspections.is_empty() {
        let mut holds = Vec::new();
        let mut seen_items = HashSet::new();
        for insp in &inspections {
            let status: String = insp.get("status");
            let retirement: Option<Value> = insp.get("retirement");
            let item_key = format!("{status}:{:?}", retirement);
            if !seen_items.insert(item_key) {
                continue;
            }
            let since = if status == "retired" {
                retirement
                    .as_ref()
                    .and_then(|r| r.get("date"))
                    .and_then(|v| v.as_str())
            } else {
                None
            };
            holds.push(ctx.retain("equipment.retired", since));
        }
        let kept: Vec<_> = holds.into_iter().flatten().collect();
        let hold = kept
            .iter()
            .find(|h| h.until.is_none())
            .cloned()
            .or_else(|| {
                let mut with_until: Vec<_> = kept.into_iter().filter(|h| h.until.is_some()).collect();
                with_until.sort_by(|a, b| b.until.cmp(&a.until));
                with_until.into_iter().next()
            });
        areas.push(ErasureAreaInput {
            key: "equipment.inspections".into(),
            title: LocalizedText::new("Geräte", "Equipment"),
            data: LocalizedText::new(
                format!(
                    "{} {}",
                    inspections.len(),
                    if inspections.len() == 1 {
                        "durchgeführte Prüfung"
                    } else {
                        "durchgeführte Prüfungen"
                    }
                ),
                format!(
                    "{} {} performed",
                    inspections.len(),
                    if inspections.len() == 1 {
                        "inspection"
                    } else {
                        "inspections"
                    }
                ),
            ),
            count: inspections.len() as i64,
            outcome: if hold.is_some() {
                ErasureOutcome::Keep
            } else {
                ErasureOutcome::Anonymize
            },
            keep_until: hold.as_ref().and_then(|h| h.until.clone()),
            reason: Some(match &hold {
                Some(h) => LocalizedText::new(
                    format!("Prüfnachweis des Geräts; {}", h.reason.de),
                    format!("Proof of inspection of the item; {}", h.reason.en),
                ),
                None => LocalizedText::new("Prüfung bleibt ohne Prüfer", "Inspection stays without inspector"),
            }),
            identity: false,
        });
    }
    Ok(areas)
}

async fn erase(pool: PgPool, person_id: String, areas: Vec<ErasureArea>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    let keys: HashSet<_> = areas.iter().map(|a| a.key.as_str()).collect();
    if keys.contains("equipment.defects") {
        anonymize_defects(&pool, &[person_id.clone()]).await?;
    }
    if keys.contains("equipment.inspections") {
        let inspections: Vec<Uuid> =
            sqlx::query_scalar("select id from equipment.inspection where inspector_person_id = $1")
                .bind(&person_id)
                .fetch_all(&pool)
                .await?;
        if !inspections.is_empty() {
            sqlx::query("update equipment.inspection set inspector_person_id = null where inspector_person_id = $1")
                .bind(&person_id)
                .execute(&pool)
                .await?;
            let ids: Vec<String> = inspections.iter().map(ToString::to_string).collect();
            sqlx::query("delete from core.history where entity = 'equipment.inspection' and entity_id = any($1)")
                .bind(&ids)
                .execute(&pool)
                .await?;
        }
    }
    Ok(())
}

async fn anonymize(pool: PgPool, person_ids: Vec<String>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    anonymize_defects(&pool, &person_ids).await
}

pub fn register_person_data() {
    person_data::register("equipment")
        .describe(describe_person)
        .erasure(erasure)
        .erase(erase)
        .anonymize(anonymize)
        .finish();
}
