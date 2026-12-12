//! Nest `CompensationLists` – ListRegistry templates.

use std::collections::{HashMap, HashSet};

use forga_core::lists::{
    list_column, list_param, list_purpose, list_title, meta_from_catalog, register_choice_parameter,
    register_list, register_person_parameter, ListData,
};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::write::visible_person_ids;

const READ: &str = "compensation.read";
const RUNS: &str = "compensation.runs";

fn kind_label(kind: &str, language: &str) -> String {
    let (de, en) = match kind {
        "compensation" => ("Entschädigung", "Compensation"),
        "loss-of-earnings" => ("Verdienstausfall", "Loss of earnings"),
        "flat-rate" => ("Pauschale", "Flat rate"),
        "expenses" => ("Auslagen", "Expenses"),
        other => return other.to_string(),
    };
    if language == "en" {
        en
    } else {
        de
    }
    .into()
}

/// Registers compensation list templates.
pub fn register_lists() {
    register_statement();
    register_year_totals();
    register_person_parameter("compensation.statement", "personId");
    register_choice_parameter("compensation.statement", "runId", |auth, _user, query, _language| async move {
        let words: Vec<String> = query
            .split_whitespace()
            .filter(|w| !w.is_empty())
            .map(|w| w.to_lowercase())
            .collect();
        let rows = sqlx::query(
            r#"select id::text as id, number, "from"::text as from_date, "to"::text as to_date
               from compensation.run order by "from" desc limit 200"#,
        )
        .fetch_all(&auth.db.pool)
        .await?;
        let mut options = Vec::new();
        for r in rows {
            let number: String = r.get("number");
            if !words.is_empty() && !words.iter().all(|w| number.to_lowercase().contains(w)) {
                continue;
            }
            options.push(json!({
                "value": r.get::<String, _>("id"),
                "label": number,
                "description": format!("{} – {}", r.get::<String, _>("from_date"), r.get::<String, _>("to_date")),
            }));
            if options.len() >= 50 {
                break;
            }
        }
        Ok(Value::Array(options))
    });
}

fn register_statement() {
    let meta = meta_from_catalog("compensation.statement", READ, true)
        .expect("catalog")
        .with_personal_data_kind("contact")
        .with_description(
            "Posten je Person eines Auszahlungslaufs oder Jahres",
            "Items per person of a payout run or year",
        )
        .with_parameters(vec![
            list_param("runId", "Auszahlungslauf", "Payout run", "choice"),
            list_param("personId", "Person", "Person", "person"),
            list_param("year", "Jahr", "Year", "year"),
        ])
        .with_purposes(vec![list_purpose(
            "treasury",
            "Abrechnung für die Kasse bzw. die Personen",
            "Statement for the treasury or the persons",
            None,
            None,
        )]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(1.8), None),
        list_column("date", "Datum", "Date", None, None),
        list_column("label", "Bezeichnung", "Label", Some(2.2), None),
        list_column("kind", "Art", "Kind", None, None),
        list_column("hours", "Std.", "Hours", Some(0.6), Some("right")),
        list_column("amount", "Betrag €", "Amount €", Some(0.9), Some("right")),
    ]);
    register_list(meta, move |auth, user, params, language, purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let year = params
                .get("year")
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                .unwrap_or_else(|| {
                    chrono::Utc::now()
                        .with_timezone(&chrono_tz::Europe::Berlin)
                        .year() as i64
                });
            let run_id = params.get("runId").and_then(Value::as_str);
            let person_id = params.get("personId").and_then(Value::as_str);
            // Nest `items.visibleFilter(user)`.
            let visible = visible_person_ids(&auth.db.pool, &user).await?;
            let allowed: Option<HashSet<String>> = match visible {
                None => Some(HashSet::new()),
                Some(None) => None,
                Some(Some(ids)) => Some(ids.into_iter().collect()),
            };
            if allowed.as_ref().is_some_and(|s| s.is_empty()) {
                return Ok(ListData {
                    title: list_title(&name, &language),
                    subtitle: Some(year.to_string()),
                    columns,
                    rows: Value::Array(vec![]),
                    personal_data: true,
                    purpose,
                    person_ids: Some(vec![]),
                });
            }
            let mut sql = String::from(
                r#"select i.person_id, i.date, i.label, i.kind, i.hours, i.amount::float8 as amount, i.working_hours, i.correction,
                          p.last_name, p.first_name, p.street, p.postal_code, p.city
                   from compensation.item i
                   left join masterdata.person p on p.id::text = i.person_id
                   where true"#,
            );
            let mut binds: Vec<String> = Vec::new();
            if let Some(run) = run_id {
                binds.push(run.to_string());
                sql.push_str(&format!(" and i.run_id::text = ${}", binds.len()));
            } else {
                binds.push(format!("{year}-01-01"));
                sql.push_str(&format!(" and i.date >= ${}", binds.len()));
                binds.push(format!("{year}-12-31"));
                sql.push_str(&format!(" and i.date <= ${}", binds.len()));
            }
            if let Some(pid) = person_id {
                binds.push(pid.to_string());
                sql.push_str(&format!(" and i.person_id = ${}", binds.len()));
            }
            sql.push_str(" order by i.person_id, i.date, i.ctid");
            let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
            for b in &binds {
                q = q.bind(b);
            }
            let rows_db = q.fetch_all(&auth.db.pool).await?;
            let mut person_ids = Vec::new();
            let mut rows: Vec<Value> = rows_db
                .into_iter()
                .filter(|r| {
                    allowed
                        .as_ref()
                        .is_none_or(|s| s.contains(&r.get::<String, _>("person_id")))
                })
                .map(|r| {
                    let pid: String = r.get("person_id");
                    person_ids.push(pid);
                    let last: Option<String> = r.get("last_name");
                    let first: Option<String> = r.get("first_name");
                    let street: Option<String> = r.get("street");
                    let postal: Option<String> = r.get("postal_code");
                    let city: Option<String> = r.get("city");
                    let address = [street, Some(format!("{} {}", postal.unwrap_or_default(), city.unwrap_or_default()).trim().to_string())]
                        .into_iter()
                        .flatten()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let display = match (last, first) {
                        (Some(l), Some(f)) if address.is_empty() => format!("{l}, {f}"),
                        (Some(l), Some(f)) => format!("{l}, {f} · {address}"),
                        _ => address,
                    };
                    let mut label: String = r.get("label");
                    if r.get::<bool, _>("working_hours") {
                        label.push_str(" (AZ)");
                    }
                    if r.get::<bool, _>("correction") {
                        label.push_str(if language == "en" {
                            " (correction)"
                        } else {
                            " (Korrektur)"
                        });
                    }
                    let kind: String = r.get("kind");
                    json!({
                        "name": display,
                        "date": r.get::<String, _>("date"),
                        "label": label,
                        "kind": kind_label(&kind, &language),
                        "hours": r.get::<Option<f64>, _>("hours"),
                        "amount": r.get::<Option<f64>, _>("amount"),
                    })
                })
                .collect();
            // Nest: `toSorted((a, b) => a.name.localeCompare(b.name) || a.date.localeCompare(b.date))`, stable.
            rows.sort_by(|a, b| {
                let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                forga_core::collation::locale_compare(&text(a, "name"), &text(b, "name"))
                    .then_with(|| text(a, "date").cmp(&text(b, "date")))
            });
            let mut seen = std::collections::HashSet::new();
            person_ids.retain(|id| seen.insert(id.clone()));
            let subtitle = if let Some(run) = run_id {
                if let Ok(Some(row)) = sqlx::query(
                    r#"select number, "from", "to" from compensation.run where id = $1"#,
                )
                .bind(Uuid::parse_str(run).ok())
                .fetch_optional(&auth.db.pool)
                .await
                {
                    Some(format!(
                        "{}: {} – {}",
                        row.get::<String, _>("number"),
                        row.get::<String, _>("from"),
                        row.get::<String, _>("to")
                    ))
                } else {
                    Some(year.to_string())
                }
            } else {
                Some(year.to_string())
            };
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle,
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_year_totals() {
    let meta = meta_from_catalog("compensation.year-totals", RUNS, true)
        .expect("catalog")
        .with_parameters(vec![list_param("year", "Jahr", "Year", "year")]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("compensation", "Entschädigung", "Compensation", Some(1.0), Some("right")),
        list_column("flat", "Pauschalen", "Flat rates", Some(1.0), Some("right")),
        list_column("loss", "Verdienstausfall", "Loss of earnings", Some(1.0), Some("right")),
        list_column("expenses", "Auslagen", "Expenses", Some(1.0), Some("right")),
        list_column("total", "Summe", "Total", Some(1.0), Some("right")),
        list_column("hint", "Hinweis", "Hint", Some(1.5), None),
    ]);
    register_list(meta, move |auth, _user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let year = params
                .get("year")
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                .unwrap_or_else(|| {
                    chrono::Utc::now()
                        .with_timezone(&chrono_tz::Europe::Berlin)
                        .year() as i64
                });
            let from = format!("{year}-01-01");
            let to = format!("{year}-12-31");
            let config: Option<Value> = sqlx::query_scalar(
                r#"select value from core.setting where section = 'compensation.general'"#,
            )
            .fetch_optional(&auth.db.pool)
            .await?;
            let tax_free_month = config
                .as_ref()
                .and_then(|v| v.get("taxFreePerMonth"))
                .and_then(|v| v.as_f64())
                .unwrap_or(250.0);
            let tax_free_year = config
                .as_ref()
                .and_then(|v| v.get("taxFreePerYear"))
                .and_then(|v| v.as_f64())
                .unwrap_or(3000.0);
            let not_restricted =
                forga_core::privacy::not_restricted_sql(&auth.db.pool, "i.person_id").await;
            let rows_sql = format!(
                r#"select i.person_id, i.kind, i.date, coalesce(i.amount, 0)::float8 as amount,
                          p.last_name, p.first_name
                   from compensation.item i
                   left join masterdata.person p on p.id::text = i.person_id
                   where i.date >= $1 and i.date <= $2
                     {not_restricted}
                   order by p.last_name nulls last, p.first_name nulls last, i.date"#
            );
            let rows_db = sqlx::query(sqlx::AssertSqlSafe(rows_sql.as_str()))
                .bind(&from)
                .bind(&to)
                .fetch_all(&auth.db.pool)
                .await?;
            struct Acc {
                name: String,
                compensation: f64,
                flat: f64,
                loss: f64,
                expenses: f64,
                total: f64,
                months: [f64; 12],
            }
            let mut by_person: HashMap<String, Acc> = HashMap::new();
            for r in rows_db {
                let pid: String = r.get("person_id");
                let display = match (
                    r.get::<Option<String>, _>("last_name"),
                    r.get::<Option<String>, _>("first_name"),
                ) {
                    (Some(l), Some(f)) => format!("{l}, {f}"),
                    _ => pid.clone(),
                };
                let amount: f64 = r.get("amount");
                let kind: String = r.get("kind");
                let date: String = r.get("date");
                let entry = by_person.entry(pid).or_insert_with(|| Acc {
                    name: display,
                    compensation: 0.0,
                    flat: 0.0,
                    loss: 0.0,
                    expenses: 0.0,
                    total: 0.0,
                    months: [0.0; 12],
                });
                entry.total += amount;
                match kind.as_str() {
                    "compensation" => entry.compensation += amount,
                    "flat-rate" => entry.flat += amount,
                    "loss-of-earnings" => entry.loss += amount,
                    "expenses" => entry.expenses += amount,
                    _ => {}
                }
                if kind != "loss-of-earnings" && kind != "expenses" {
                    if let Ok(month) = date.get(5..7).unwrap_or("00").parse::<usize>() {
                        if (1..=12).contains(&month) {
                            entry.months[month - 1] += amount;
                        }
                    }
                }
            }
            let mut rows: Vec<(String, Value)> = by_person
                .into_iter()
                .map(|(pid, acc)| {
                    let months_above: Vec<usize> = acc
                        .months
                        .iter()
                        .enumerate()
                        .filter_map(|(i, v)| (*v > tax_free_month).then_some(i + 1))
                        .collect();
                    let taxable: f64 = acc.months.iter().sum();
                    let above_year = taxable > tax_free_year;
                    let mut hint_parts: Vec<String> = Vec::new();
                    if above_year {
                        hint_parts.push(
                            if language == "en" {
                                "above annual allowance"
                            } else {
                                "über Jahresfreibetrag"
                            }
                            .into(),
                        );
                    }
                    if !months_above.is_empty() {
                        hint_parts.push(format!(
                            "{} {}",
                            if language == "en" { "months" } else { "Monate" },
                            months_above
                                .iter()
                                .map(|m| m.to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                    }
                    let hint = hint_parts.join("; ");
                    (
                        pid,
                        json!({
                            "name": acc.name,
                            "compensation": (acc.compensation * 100.0).round() / 100.0,
                            "flat": (acc.flat * 100.0).round() / 100.0,
                            "loss": (acc.loss * 100.0).round() / 100.0,
                            "expenses": (acc.expenses * 100.0).round() / 100.0,
                            "total": (acc.total * 100.0).round() / 100.0,
                            "hint": hint,
                        }),
                    )
                })
                .collect();
            rows.sort_by(|a, b| {
                a.1.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.1.get("name").and_then(Value::as_str).unwrap_or(""))
            });
            let person_ids: Vec<String> = rows.iter().map(|(pid, _)| pid.clone()).collect();
            let row_values: Vec<Value> = rows.into_iter().map(|(_, v)| v).collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(year.to_string()),
                columns,
                rows: Value::Array(row_values),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

use chrono::Datelike;
