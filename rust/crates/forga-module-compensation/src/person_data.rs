//! Compensation person describe + erasure (Nest `CompensationData` / `CompensationRetention`).

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Utc};
use forga_core::person_data::{
    self, AnonymizeContext, ANONYMIZED_NAME, DescribeContext, ErasureArea, ErasureAreaInput, ErasureContext,
    ErasureOutcome, LocalizedText, PersonDataBlock, PersonDataRecords, PersonDataSection,
};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

async fn describe_person(pool: PgPool, person_id: String, ctx: DescribeContext) -> Result<Vec<PersonDataSection>, sqlx::Error> {
    let items = sqlx::query(
        r#"select i.id::text as id, i.source, i.label, i.kind, i.date, i.hours, i.amount::float8 as amount,
                  i.working_hours, i.correction, i.reason, i.run_id,
                  r.number as run_number, r.status as run_status, r.paid_at, r.manual_payouts
           from compensation.item i
           left join compensation.run r on r.id = i.run_id
           where i.person_id = $1
           order by i.date desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    let functions = sqlx::query(
        r#"select id::text as id, function_key, "from", "to"
           from compensation.function_holder
           where person_id = $1
           order by "from" desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if items.is_empty() && functions.is_empty() {
        return Ok(vec![]);
    }

    let config: Option<Value> = sqlx::query_scalar(
        r#"select value from core.setting where section = 'compensation.general'"#,
    )
    .fetch_optional(&pool)
    .await?;
    let function_names: HashMap<String, String> = config
        .as_ref()
        .and_then(|v| v.get("functionAllowances"))
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|f| {
            let key = f.get("key")?.as_str()?.to_string();
            let name = f.get("name")?;
            let label = name
                .get(ctx.language.as_str())
                .or_else(|| name.get("de"))
                .and_then(|v| v.as_str())
                .unwrap_or(&key)
                .to_string();
            Some((key, label))
        })
        .collect();

    let by_partner: bool = sqlx::query_scalar(
        r#"select coalesce(bank->>'businessPartner', '') <> '' or coalesce(bank->>'contractAccount', '') <> ''
           from masterdata.person where id::text = $1"#,
    )
    .bind(&person_id)
    .fetch_optional(&pool)
    .await?
    .unwrap_or(false);

    let kinds = |k: &str| match k {
        "compensation" => ctx.t("Entschädigung nach Stunden", "Hourly compensation"),
        "loss-of-earnings" => ctx.t("Verdienstausfall", "Loss of earnings"),
        "flat-rate" => ctx.t("Pauschale", "Flat rate"),
        "expenses" => ctx.t("Auslagen", "Expenses"),
        _ => k.to_string(),
    };
    let sources = |s: &str| match s {
        "incident" => ctx.t("Einsatz", "Incident"),
        "training" => ctx.t("Dienst", "Session"),
        "function" => ctx.t("Funktion", "Function"),
        "manual" => ctx.t("von Hand erfasst", "entered by hand"),
        "duty" => ctx.t("Dienst als Einsatzleiter vom Dienst", "Duty officer service"),
        "course" => ctx.t("Lehrgang", "Course"),
        _ => s.to_string(),
    };
    let statuses = |s: &str| match s {
        "draft" => ctx.t("in Vorbereitung", "in preparation"),
        "closed" => ctx.t("abgeschlossen", "closed"),
        "handed-over" => ctx.t("an die Kasse übergeben", "handed over to the treasury"),
        "paid" => ctx.t("ausgezahlt", "paid"),
        _ => s.to_string(),
    };

    let payout = |row: &sqlx::postgres::PgRow| -> String {
        let run_id: Option<Uuid> = row.get("run_id");
        if run_id.is_none() {
            return ctx.t("noch in keinem Lauf", "not yet in a run");
        }
        let number: Option<String> = row.get("run_number");
        let status: Option<String> = row.get("run_status");
        let paid_at: Option<DateTime<Utc>> = row.get("paid_at");
        let manuals: Option<Value> = row.get("manual_payouts");
        let status_s = status.as_deref().unwrap_or("");
        let manual = manuals
            .as_ref()
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .find(|p| {
                p.get("personIds")
                    .and_then(|ids| ids.as_array())
                    .into_iter()
                    .flatten()
                    .any(|id| id.as_str() == Some(person_id.as_str()))
                    && p.get("key").and_then(|v| v.as_str()) == Some(person_id.as_str())
            });
        let way = if status_s == "draft" {
            String::new()
        } else if let Some(m) = manual {
            let paid = m
                .get("paidAt")
                .and_then(|v| v.as_str())
                .map(|d| format!(" (bezahlt am {})", ctx.date(Some(d))))
                .or_else(|| {
                    m.get("paidAt")
                        .and_then(|v| v.as_str())
                        .map(|d| format!(" (paid on {})", ctx.date(Some(d))))
                });
            // Build bilingual via ctx.t
            let paid_de = m
                .get("paidAt")
                .and_then(|v| v.as_str())
                .map(|d| format!(" (bezahlt am {})", ctx.date(Some(d))))
                .unwrap_or_default();
            let paid_en = m
                .get("paidAt")
                .and_then(|v| v.as_str())
                .map(|d| format!(" (paid on {})", ctx.date(Some(d))))
                .unwrap_or_default();
            let _ = paid;
            ctx.t(
                &format!("ohne Bankverbindung, auf anderem Weg{paid_de}"),
                &format!("without bank account, another way{paid_en}"),
            )
        } else if by_partner {
            ctx.t("Geschäftspartnerkonto", "business partner account")
        } else {
            ctx.t("Überweisung", "bank transfer")
        };
        [
            format!("{} {}", ctx.t("Lauf", "Run"), number.unwrap_or_default()),
            statuses(status_s),
            paid_at.map(|t| ctx.date_of(t)).unwrap_or_default(),
            way,
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
    };

    let mut blocks = Vec::new();
    let mut years: BTreeMap<String, (i64, f64, f64)> = BTreeMap::new();
    if !items.is_empty() {
        let mut rows = Vec::new();
        for i in &items {
            let date: String = i.get("date");
            let year = date[..4.min(date.len())].to_string();
            let entry = years.entry(year).or_insert((0, 0.0, 0.0));
            entry.0 += 1;
            entry.1 += i.get::<Option<f64>, _>("amount").unwrap_or(0.0);
            entry.2 += i.get::<Option<f64>, _>("hours").unwrap_or(0.0);
            let mut kind_parts = vec![kinds(&i.get::<String, _>("kind"))];
            if i.get::<bool, _>("working_hours") {
                kind_parts.push(ctx.t("während der Arbeitszeit", "during working hours"));
            }
            if i.get::<bool, _>("correction") {
                kind_parts.push(ctx.t("Korrektur", "correction"));
            }
            rows.push(vec![
                ctx.date(Some(&date)),
                [sources(&i.get::<String, _>("source")), i.get::<String, _>("label")]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(": "),
                kind_parts.join(", "),
                i.get::<Option<f64>, _>("hours")
                    .map(|h| ctx.number(h, Some(2)))
                    .unwrap_or_else(|| "–".into()),
                ctx.money(i.get::<Option<f64>, _>("amount")),
                payout(i),
                {
                    let reason: String = i.get("reason");
                    ctx.value(Some(reason.as_str()).filter(|s| !s.is_empty()))
                },
            ]);
        }
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Posten", "Items")),
            columns: vec![
                ctx.t("Datum", "Date"),
                ctx.t("Anlass", "Occasion"),
                ctx.t("Art", "Kind"),
                ctx.t("Stunden", "Hours"),
                ctx.t("Betrag", "Amount"),
                ctx.t("Auszahlung", "Payout"),
                ctx.t("Bemerkung", "Remark"),
            ],
            rows,
            summary: years
                .iter()
                .map(|(year, (count, amount, _))| {
                    ctx.t(
                        &format!("{year}: {count} Posten, {}", ctx.money(Some(*amount))),
                        &format!("{year}: {count} items, {}", ctx.money(Some(*amount))),
                    )
                })
                .collect(),
        });
    }
    if !functions.is_empty() {
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t(
                "Funktionen mit Aufwandsentschädigung",
                "Functions with allowance",
            )),
            columns: vec![ctx.t("Funktion", "Function"), ctx.t("Von", "From"), ctx.t("Bis", "Until")],
            rows: functions
                .iter()
                .map(|f| {
                    let key: String = f.get("function_key");
                    vec![
                        function_names
                            .get(&key)
                            .cloned()
                            .unwrap_or_else(|| ctx.t("Funktion (nicht mehr in der Satzung)", "function (no longer in the statute)")),
                        ctx.date(Some(&f.get::<String, _>("from"))),
                        ctx.date(f.get::<Option<String>, _>("to").as_deref()),
                    ]
                })
                .collect(),
            summary: vec![],
        });
    }

    Ok(vec![PersonDataSection {
        key: "compensation".into(),
        title: ctx.t("Entschädigung", "Compensation"),
        activity: "compensation.payouts".into(),
        categories: vec![
            ctx.t("Entschädigungsposten und Beträge", "Compensation items and amounts"),
            ctx.t("Auszahlungen", "Payouts"),
            ctx.t("Funktionen", "Functions"),
        ],
        health: false,
        blocks,
        records: vec![
            PersonDataRecords {
                entity: "compensation.item".into(),
                ids: items.iter().map(|i| i.get("id")).collect(),
                label: Some(ctx.t("Posten", "Item")),
            },
            PersonDataRecords {
                entity: "compensation.function_holder".into(),
                ids: functions.iter().map(|f| f.get("id")).collect(),
                label: Some(ctx.t("Funktion", "Function")),
            },
        ],
        labels: vec![],
    }])
}

async fn anonymize_runs(pool: &PgPool, person_ids: &[String]) -> Result<(), sqlx::Error> {
    let ids: HashSet<&str> = person_ids.iter().map(String::as_str).collect();
    let runs = sqlx::query(
        r#"select id, manual_payouts, without_iban from compensation.run where status <> 'draft'"#,
    )
    .fetch_all(pool)
    .await?;
    let mut changed = Vec::new();
    for run in &runs {
        let manuals: Value = run.get("manual_payouts");
        let without: Value = run.get("without_iban");
        let arr = manuals.as_array().cloned().unwrap_or_default();
        let names: HashSet<String> = arr
            .iter()
            .filter(|p| {
                p.get("personIds")
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
                    .any(|id| id.as_str().is_some_and(|s| ids.contains(s)))
            })
            .filter_map(|p| p.get("name").and_then(|v| v.as_str()).map(str::to_string))
            .collect();
        if names.is_empty() {
            continue;
        }
        let new_manuals: Vec<Value> = arr
            .into_iter()
            .map(|p| {
                let hit = p
                    .get("personIds")
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
                    .any(|id| id.as_str().is_some_and(|s| ids.contains(s)));
                if hit {
                    let mut obj = p.as_object().cloned().unwrap_or_default();
                    obj.insert("name".into(), json!(ANONYMIZED_NAME));
                    Value::Object(obj)
                } else {
                    p
                }
            })
            .collect();
        let new_without: Vec<Value> = without
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|n| {
                if n.as_str().is_some_and(|s| names.contains(s)) {
                    json!(ANONYMIZED_NAME)
                } else {
                    n
                }
            })
            .collect();
        let id: Uuid = run.get("id");
        sqlx::query("update compensation.run set manual_payouts = $2, without_iban = $3 where id = $1")
            .bind(id)
            .bind(Value::Array(new_manuals))
            .bind(Value::Array(new_without))
            .execute(pool)
            .await?;
        changed.push(id.to_string());
    }
    if !changed.is_empty() {
        sqlx::query("delete from core.history where entity = 'compensation.run' and entity_id = any($1)")
            .bind(&changed)
            .execute(pool)
            .await?;
    }
    Ok(())
}

async fn erasure(pool: PgPool, person_id: String, ctx: ErasureContext) -> Result<Vec<ErasureAreaInput>, sqlx::Error> {
    let mut areas = Vec::new();
    let title = LocalizedText::new("Entschädigung", "Compensation");
    let items = sqlx::query(
        r#"select i.id, i.run_id, r.paid_at
           from compensation.item i
           left join compensation.run r on r.id = i.run_id
           where i.person_id = $1"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    let in_runs: Vec<_> = items.iter().filter(|i| i.get::<Option<Uuid>, _>("run_id").is_some()).collect();
    if !in_runs.is_empty() {
        let mut run_map: HashMap<Uuid, Option<DateTime<Utc>>> = HashMap::new();
        for i in &in_runs {
            if let Some(id) = i.get::<Option<Uuid>, _>("run_id") {
                run_map.entry(id).or_insert(i.get("paid_at"));
            }
        }
        let unpaid = run_map.values().any(|p| p.is_none());
        let latest = run_map
            .values()
            .filter_map(|p| p.map(|t| t.date_naive().format("%Y-%m-%d").to_string()))
            .max()
            .unwrap_or_default();
        let hold = if unpaid {
            Some(forga_core::person_data::RetentionHold {
                until: None,
                reason: LocalizedText::new(
                    "Auszahlungslauf noch nicht ausgezahlt",
                    "Payout run not paid out yet",
                ),
            })
        } else {
            ctx.retain("compensation.runs", Some(&latest))
        };
        areas.push(ErasureAreaInput {
            key: "compensation.payouts".into(),
            title: title.clone(),
            data: LocalizedText::new(
                format!(
                    "{} Posten in {} {}",
                    in_runs.len(),
                    run_map.len(),
                    if run_map.len() == 1 {
                        "Auszahlungslauf"
                    } else {
                        "Auszahlungsläufen"
                    }
                ),
                format!(
                    "{} {} in {} payout {}",
                    in_runs.len(),
                    if in_runs.len() == 1 { "item" } else { "items" },
                    run_map.len(),
                    if run_map.len() == 1 { "run" } else { "runs" }
                ),
            ),
            count: in_runs.len() as i64,
            outcome: if hold.is_some() {
                ErasureOutcome::Keep
            } else {
                ErasureOutcome::Anonymize
            },
            keep_until: hold.as_ref().and_then(|h| h.until.clone()),
            reason: Some(match &hold {
                Some(h) => LocalizedText::new(
                    format!("Kassenunterlage; {}", h.reason.de),
                    format!("Booking record; {}", h.reason.en),
                ),
                None => LocalizedText::new(
                    "Beträge bleiben ohne Begründungen und Namen",
                    "Amounts stay without reasons and names",
                ),
            }),
            identity: false,
        });
    }
    let open = items.len() as i64 - in_runs.len() as i64;
    let functions: i64 =
        sqlx::query_scalar("select count(*) from compensation.function_holder where person_id = $1")
            .bind(&person_id)
            .fetch_one(&pool)
            .await?;
    if open > 0 || functions > 0 {
        let mut parts_de = Vec::new();
        let mut parts_en = Vec::new();
        if open > 0 {
            parts_de.push(format!("{open} offene{} Posten", if open == 1 { "r" } else { "" }));
            parts_en.push(format!("{open} open {}", if open == 1 { "item" } else { "items" }));
        }
        if functions > 0 {
            parts_de.push(format!(
                "{functions} {} mit Aufwandsentschädigung",
                if functions == 1 { "Funktion" } else { "Funktionen" }
            ));
            parts_en.push(format!(
                "{functions} {} with allowance",
                if functions == 1 { "function" } else { "functions" }
            ));
        }
        areas.push(ErasureAreaInput {
            key: "compensation.open".into(),
            title,
            data: LocalizedText::new(parts_de.join(", "), parts_en.join(", ")),
            count: open + functions,
            outcome: ErasureOutcome::Delete,
            keep_until: None,
            reason: None,
            identity: false,
        });
    }
    Ok(areas)
}

async fn erase(pool: PgPool, person_id: String, areas: Vec<ErasureArea>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    let keys: HashSet<_> = areas.iter().map(|a| a.key.as_str()).collect();
    if keys.contains("compensation.open") {
        let items: Vec<Uuid> =
            sqlx::query_scalar("select id from compensation.item where person_id = $1 and run_id is null")
                .bind(&person_id)
                .fetch_all(&pool)
                .await?;
        let functions: Vec<Uuid> =
            sqlx::query_scalar("select id from compensation.function_holder where person_id = $1")
                .bind(&person_id)
                .fetch_all(&pool)
                .await?;
        let ids: Vec<String> = items
            .iter()
            .chain(functions.iter())
            .map(ToString::to_string)
            .collect();
        if !ids.is_empty() {
            sqlx::query(
                r#"delete from core.history
                   where entity in ('compensation.item', 'compensation.function_holder')
                     and entity_id = any($1)"#,
            )
            .bind(&ids)
            .execute(&pool)
            .await?;
        }
        sqlx::query("delete from compensation.item where person_id = $1 and run_id is null")
            .bind(&person_id)
            .execute(&pool)
            .await?;
        sqlx::query("delete from compensation.function_holder where person_id = $1")
            .bind(&person_id)
            .execute(&pool)
            .await?;
    }
    if keys.contains("compensation.payouts") {
        let items: Vec<Uuid> =
            sqlx::query_scalar("select id from compensation.item where person_id = $1 and run_id is not null")
                .bind(&person_id)
                .fetch_all(&pool)
                .await?;
        if !items.is_empty() {
            sqlx::query("update compensation.item set reason = '' where id = any($1)")
                .bind(&items)
                .execute(&pool)
                .await?;
            let ids: Vec<String> = items.iter().map(ToString::to_string).collect();
            sqlx::query("delete from core.history where entity = 'compensation.item' and entity_id = any($1)")
                .bind(&ids)
                .execute(&pool)
                .await?;
        }
        anonymize_runs(&pool, &[person_id]).await?;
    }
    Ok(())
}

async fn anonymize(pool: PgPool, person_ids: Vec<String>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    anonymize_runs(&pool, &person_ids).await
}

pub fn register_person_data() {
    person_data::register("compensation")
        .describe(describe_person)
        .erasure(erasure)
        .erase(erase)
        .anonymize(anonymize)
        .finish();
}
