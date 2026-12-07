//! Debtors and address book as third-party source (Nest `DebtorsThirdParty` / `cost-recovery.debtors`).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::person_data::{Language, PersonDataBlock, PersonDataSection};
use forga_core::third_party::{EraseOutcome, SourceRegistration};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

const SOURCE: &str = "cost-recovery.debtors";
const BOOK: &str = "book:";

fn status_label(status: &str, language: Language) -> String {
    match (status, language) {
        ("draft", Language::En) => "Draft".into(),
        ("draft", _) => "Entwurf".into(),
        ("review", Language::En) => "In review".into(),
        ("review", _) => "in Prüfung".into(),
        ("issued", Language::En) => "Issued".into(),
        ("issued", _) => "erlassen".into(),
        ("handed-over", Language::En) => "Handed over to the treasury".into(),
        ("handed-over", _) => "an die Kasse übergeben".into(),
        ("paid", Language::En) => "Paid".into(),
        ("paid", _) => "bezahlt".into(),
        ("objection", Language::En) => "Objection".into(),
        ("objection", _) => "Widerspruch".into(),
        ("cancelled", Language::En) => "Cancelled".into(),
        ("cancelled", _) => "aufgehoben".into(),
        ("amended", Language::En) => "Amended".into(),
        ("amended", _) => "geändert".into(),
        ("discarded", Language::En) => "Discarded".into(),
        ("discarded", _) => "verworfen".into(),
        _ => status.to_string(),
    }
}

fn address(street: &str, postal: &str, city: &str) -> String {
    let city_line = [postal, city].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
    [street, city_line.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

fn berlin_day(at: DateTime<Utc>) -> String {
    at.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

fn like_pattern(query: &str) -> String {
    format!(
        "%{}%",
        query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}

fn matches_debtor(d: &Value, q: &str) -> bool {
    let q = q.to_lowercase();
    ["name", "street", "city"]
        .iter()
        .any(|f| d.get(*f).and_then(Value::as_str).is_some_and(|v| v.to_lowercase().contains(&q)))
}

fn split_ids(ids: &[String]) -> (Vec<Uuid>, Vec<(Uuid, usize, String)>) {
    let mut book = Vec::new();
    let mut debtors = Vec::new();
    for id in ids {
        if let Some(rest) = id.strip_prefix(BOOK) {
            if let Ok(u) = Uuid::parse_str(rest) {
                book.push(u);
            }
            continue;
        }
        let mut parts = id.splitn(2, ':');
        let (Some(notice), Some(index)) = (parts.next(), parts.next()) else {
            continue;
        };
        if let (Ok(nid), Ok(idx)) = (Uuid::parse_str(notice), index.parse::<usize>()) {
            debtors.push((nid, idx, id.clone()));
        }
    }
    (book, debtors)
}

pub fn register_third_party() {
    SourceRegistration::new(SOURCE, "cost-recovery")
        .search(|pool, query, language| async move {
            let like = like_pattern(&query);
            let notice_ids: Vec<Uuid> = sqlx::query_scalar(
                r#"select id from cost_recovery.notice where debtors::text ilike $1 escape '\' limit 100"#,
            )
            .bind(&like)
            .fetch_all(&pool)
            .await?;
            let notices = if notice_ids.is_empty() {
                vec![]
            } else {
                sqlx::query(
                    r#"select id, number, debtors, status, issued_at, created_at
                       from cost_recovery.notice where id = any($1)"#,
                )
                .bind(&notice_ids)
                .fetch_all(&pool)
                .await?
            };
            let book = sqlx::query(
                r#"select id, name, street, postal_code, city, role
                   from cost_recovery.address_book
                   where name ilike $1 escape '\' or street ilike $1 escape '\' or city ilike $1 escape '\'
                   limit 100"#,
            )
            .bind(&like)
            .fetch_all(&pool)
            .await?;
            let de = language != Language::En;
            let mut hits = Vec::new();
            for n in notices {
                let debtors: Value = n.get("debtors");
                let Some(arr) = debtors.as_array() else { continue };
                for (index, d) in arr.iter().enumerate() {
                    let name = d.get("name").and_then(Value::as_str).unwrap_or("");
                    if name.is_empty() || !matches_debtor(d, &query) {
                        continue;
                    }
                    let date = n
                        .get::<Option<DateTime<Utc>>, _>("issued_at")
                        .or_else(|| Some(n.get("created_at")))
                        .map(berlin_day);
                    hits.push(json!({
                        "id": format!("{}:{index}", n.get::<Uuid, _>("id")),
                        "name": name,
                        "address": address(
                            d.get("street").and_then(Value::as_str).unwrap_or(""),
                            d.get("postalCode").and_then(Value::as_str).unwrap_or(""),
                            d.get("city").and_then(Value::as_str).unwrap_or(""),
                        ),
                        "reference": format!("{} {}", if de { "Kostenbescheid" } else { "Cost notice" }, n.get::<String, _>("number")),
                        "role": d.get("role").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(if de { "Kostenschuldner" } else { "Debtor" }),
                        "date": date,
                        "details": status_label(&n.get::<String, _>("status"), language),
                    }));
                }
            }
            for b in book {
                let role: String = b.get("role");
                let role = if role.is_empty() {
                    if de {
                        "Kostenschuldner".to_string()
                    } else {
                        "Debtor".to_string()
                    }
                } else {
                    role
                };
                hits.push(json!({
                    "id": format!("{BOOK}{}", b.get::<Uuid, _>("id")),
                    "name": b.get::<String, _>("name"),
                    "address": address(&b.get::<String, _>("street"), &b.get::<String, _>("postal_code"), &b.get::<String, _>("city")),
                    "reference": if de { "Adressbuch Kostenersatz" } else { "Address book of the cost recovery" },
                    "role": role,
                    "date": Value::Null,
                    "details": "",
                }));
            }
            Ok(hits)
        })
        .describe(|pool, ids, ctx| async move {
            let (book, debtors) = split_ids(&ids);
            let notice_ids: Vec<Uuid> = debtors.iter().map(|(id, _, _)| *id).collect::<HashSet<_>>().into_iter().collect();
            let notices = if notice_ids.is_empty() {
                HashMap::new()
            } else {
                sqlx::query(
                    r#"select id, number, debtors, status, issued_at, created_at, dispatch_number, alarm_keyword, positions
                       from cost_recovery.notice where id = any($1)"#,
                )
                .bind(&notice_ids)
                .fetch_all(&pool)
                .await?
                .into_iter()
                .map(|r| (r.get::<Uuid, _>("id"), r))
                .collect::<HashMap<_, _>>()
            };
            let mut rows = Vec::new();
            for (notice_id, index, _) in &debtors {
                let Some(notice) = notices.get(notice_id) else { continue };
                let debtors_json: Value = notice.get("debtors");
                let Some(debtor) = debtors_json.as_array().and_then(|a| a.get(*index)) else {
                    continue;
                };
                let positions: Value = notice.get("positions");
                let amount = positions
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| p.get("amount").and_then(Value::as_f64))
                    .sum::<f64>();
                let date = notice
                    .get::<Option<DateTime<Utc>>, _>("issued_at")
                    .unwrap_or_else(|| notice.get("created_at"));
                rows.push(vec![
                    notice.get::<String, _>("number"),
                    ctx.date_time_of(date),
                    format!(
                        "{} · {}",
                        notice.get::<String, _>("dispatch_number"),
                        notice.get::<String, _>("alarm_keyword")
                    ),
                    status_label(&notice.get::<String, _>("status"), ctx.language),
                    ctx.money(Some(amount)),
                    [
                        debtor.get("name").and_then(Value::as_str).unwrap_or(""),
                        address(
                            debtor.get("street").and_then(Value::as_str).unwrap_or(""),
                            debtor.get("postalCode").and_then(Value::as_str).unwrap_or(""),
                            debtor.get("city").and_then(Value::as_str).unwrap_or(""),
                        )
                        .as_str(),
                        debtor.get("role").and_then(Value::as_str).unwrap_or(""),
                    ]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("; "),
                ]);
            }
            let entries = if book.is_empty() {
                vec![]
            } else {
                sqlx::query(
                    r#"select id, name, street, postal_code, city, role, notes from cost_recovery.address_book where id = any($1)"#,
                )
                .bind(&book)
                .fetch_all(&pool)
                .await?
            };
            if rows.is_empty() && entries.is_empty() {
                return Ok(vec![]);
            }
            let mut blocks = Vec::new();
            if !rows.is_empty() {
                blocks.push(PersonDataBlock::Table {
                    title: None,
                    columns: vec![
                        ctx.t("Bescheid", "Notice"),
                        ctx.t("Datum", "Date"),
                        ctx.t("Einsatz", "Incident"),
                        ctx.t("Stand", "State"),
                        ctx.t("Betrag", "Amount"),
                        ctx.t("Gespeicherte Angaben zu Ihnen", "Data stored about you"),
                    ],
                    rows,
                    summary: vec![],
                });
            }
            for b in entries {
                blocks.push(PersonDataBlock::Fields {
                    title: Some(ctx.t(
                        "Adressbuch des Kostenersatzes",
                        "Address book of the cost recovery",
                    )),
                    rows: vec![
                        (ctx.t("Name", "Name"), b.get::<String, _>("name")),
                        (
                            ctx.t("Anschrift", "Address"),
                            ctx.value(Some(&address(
                                &b.get::<String, _>("street"),
                                &b.get::<String, _>("postal_code"),
                                &b.get::<String, _>("city"),
                            ))),
                        ),
                        (ctx.t("Rolle", "Role"), ctx.value(Some(&b.get::<String, _>("role")))),
                        (ctx.t("Notiz", "Note"), ctx.value(Some(&b.get::<String, _>("notes")))),
                    ],
                });
            }
            Ok(vec![PersonDataSection {
                key: SOURCE.into(),
                title: ctx.t("Kostenbescheide", "Cost notices"),
                activity: "cost-recovery.notices".into(),
                categories: vec![ctx.t(
                    "Name, Anschrift, Einsatz, Beträge, Zahlungen",
                    "Name, address, incident, amounts, payments",
                )],
                health: false,
                records: vec![],
                labels: vec![],
                blocks,
            }])
        })
        .erase(|pool, ids| async move {
            let (book, debtors) = split_ids(&ids);
            let mut result = HashMap::new();
            if !book.is_empty() {
                let existing: Vec<Uuid> = sqlx::query_scalar(
                    r#"select id from cost_recovery.address_book where id = any($1)"#,
                )
                .bind(&book)
                .fetch_all(&pool)
                .await?;
                if !existing.is_empty() {
                    let ids_text: Vec<String> = existing.iter().map(|u| u.to_string()).collect();
                    sqlx::query(
                        r#"delete from core.history where entity = 'cost_recovery.address_book' and entity_id = any($1)"#,
                    )
                    .bind(&ids_text)
                    .execute(&pool)
                    .await?;
                    sqlx::query(r#"delete from cost_recovery.address_book where id = any($1)"#)
                        .bind(&existing)
                        .execute(&pool)
                        .await?;
                    for id in existing {
                        result.insert(
                            format!("{BOOK}{id}"),
                            EraseOutcome { outcome: "deleted", code: None },
                        );
                    }
                }
            }
            for (notice_id, index, id) in debtors {
                let notice = sqlx::query(
                    r#"select id, debtors, status from cost_recovery.notice where id = $1"#,
                )
                .bind(notice_id)
                .fetch_optional(&pool)
                .await?;
                let Some(notice) = notice else { continue };
                let mut debtors_json: Value = notice.get("debtors");
                let Some(arr) = debtors_json.as_array_mut() else { continue };
                if index >= arr.len() {
                    continue;
                }
                let status: String = notice.get("status");
                if status != "draft" {
                    result.insert(
                        id,
                        EraseOutcome {
                            outcome: "kept",
                            code: Some("privacy.thirdPartyFinancialRecord".into()),
                        },
                    );
                    continue;
                }
                let name = arr[index]
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(obj) = arr[index].as_object_mut() {
                    for key in ["name", "street", "postalCode", "city", "role"] {
                        obj.insert(key.into(), json!(""));
                    }
                }
                sqlx::query(r#"update cost_recovery.notice set debtors = $2 where id = $1"#)
                    .bind(notice_id)
                    .bind(&debtors_json)
                    .execute(&pool)
                    .await?;
                if !name.is_empty() {
                    let pattern = format!("%{}%", name.replace('%', "\\%").replace('_', "\\_"));
                    sqlx::query(
                        r#"update core.history set changes = changes - 'debtors'
                           where entity = 'cost_recovery.notice' and entity_id = $1
                             and (changes->'debtors')::text ilike $2 escape '\'"#,
                    )
                    .bind(notice_id.to_string())
                    .bind(&pattern)
                    .execute(&pool)
                    .await?;
                }
                result.insert(id, EraseOutcome { outcome: "anonymized", code: None });
            }
            Ok(result)
        })
        .register();
}
