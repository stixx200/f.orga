//! Nest `CostRecoveryLists` – list templates registered with `forga_core::lists`.

use forga_core::lists::{
    list_param, meta_from_catalog, register_list, ListData, ListMeta, ListParamDef,
};
use serde_json::{json, Value};
use sqlx::Row;

use crate::calculation::{paid_of, round2, total_of};
use crate::is_overdue;
use crate::reads::load_candidates;
use crate::settings::load_config;
use crate::write::READ;

const OPEN: &[&str] = &["issued", "handed-over", "objection"];
const ENDED: &[&str] = &["cancelled", "amended", "discarded"];

fn col(key: &str, de: &str, en: &str, width: Option<f64>, align: Option<&str>) -> Value {
    let mut obj = json!({ "key": key, "label": { "de": de, "en": en } });
    if let Some(w) = width {
        obj.as_object_mut().unwrap().insert("width".into(), json!(w));
    }
    if let Some(a) = align {
        obj.as_object_mut().unwrap().insert("align".into(), json!(a));
    }
    obj
}

fn period_defaults(params: &Value) -> (String, String) {
    let year = chrono::Utc::now()
        .with_timezone(&chrono_tz::Europe::Berlin)
        .format("%Y")
        .to_string();
    let from = params
        .get("from")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{year}-01-01"));
    let to = params
        .get("to")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{year}-12-31"));
    (from, to)
}

fn title_of(name: &Value, language: &str) -> String {
    name.get(language)
        .and_then(Value::as_str)
        .or_else(|| name.get("de").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

fn meta(id: &str) -> ListMeta {
    meta_from_catalog(id, READ, false).expect("cost-recovery list catalog")
}

fn period_params() -> Vec<ListParamDef> {
    vec![
        list_param("from", "Von", "From", "date"),
        list_param("to", "Bis", "To", "date"),
    ]
}

/// Registers the four Nest cost-recovery list templates.
pub fn register_lists() {
    register_without_notice();
    register_open();
    register_per_year();
    register_fire_alarms();
}

fn register_without_notice() {
    let name = json!({
        "de": "Zur Abrechnung freigegebene Einsätze ohne Bescheid",
        "en": "Incidents released for billing without notice"
    });
    let columns = json!([
        col("date", "Datum", "Date", None, None),
        col("number", "Einsatz-Nr.", "Incident no.", None, None),
        col("keyword", "Stichwort", "Keyword", None, None),
        col("location", "Ort", "Location", Some(2.0), None),
        col("released", "Freigegeben", "Released", None, None),
    ]);
    register_list(
        meta("cost-recovery.without-notice").with_parameters(period_params()),
        move |auth, _user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let (from, to) = period_defaults(&params);
            let candidates = load_candidates(&auth.db.pool, &from, &to).await?;
            let rows: Vec<Value> = candidates
                .into_iter()
                .filter(|c| {
                    c.get("noticeId").and_then(Value::as_str).is_none()
                        && c.get("released").and_then(Value::as_bool).unwrap_or(false)
                        && c.get("assessment").and_then(Value::as_str) != Some("declined")
                })
                .map(|c| {
                    let released = c.get("released").and_then(Value::as_bool).unwrap_or(false);
                    json!({
                        "date": c.get("alarmedAt").and_then(Value::as_str).unwrap_or("").get(..10).unwrap_or(""),
                        "number": c.get("dispatchNumber"),
                        "keyword": c.get("alarmKeyword"),
                        "location": c.get("location"),
                        "released": if released {
                            if language == "de" { "ja" } else { "yes" }
                        } else if language == "de" {
                            "nein"
                        } else {
                            "no"
                        },
                    })
                })
                .collect();
            Ok(ListData {
                title: title_of(&name, &language),
                subtitle: Some(format!("{from} – {to}")),
                columns,
                rows: json!(rows),
                personal_data: false,
                purpose: None,
                person_ids: None,
            })
        }
    });
}

fn register_open() {
    let name = json!({ "de": "Offene Bescheide", "en": "Open notices" });
    let columns = json!([
        col("number", "Aktenzeichen", "File no.", None, None),
        col("debtor", "Kostenschuldner", "Debtor", Some(2.0), None),
        col("amount", "Betrag €", "Amount €", Some(1.0), Some("right")),
        col("open", "Offen €", "Open €", Some(1.0), Some("right")),
        col("due", "Fällig", "Due", None, None),
        col("overdue", "Überfällig", "Overdue", None, None),
        col("status", "Status", "Status", None, None),
    ]);
    register_list(
        meta("cost-recovery.open").with_description(
            "Erlassen bzw. übergeben, nicht bezahlt",
            "Issued or handed over, not paid",
        ),
        move |auth, _user, _params, language, _purpose| {
            let columns = columns.clone();
            let name = name.clone();
            async move {
                let today = chrono::Utc::now()
                    .with_timezone(&chrono_tz::Europe::Berlin)
                    .format("%Y-%m-%d")
                    .to_string();
                let rows_db = sqlx::query(
                    r#"select number, debtors, positions, payments, reminders, due_on, status
                       from cost_recovery.notice
                       where status = any($1)
                       order by due_on asc nulls last"#,
                )
                .bind(OPEN)
                .fetch_all(&auth.db.pool)
                .await?;
                let yes = if language == "de" { "ja" } else { "yes" };
                let rows: Vec<Value> = rows_db
                    .into_iter()
                    .map(|r| {
                        let status: String = r.get("status");
                        let positions: Value = r.get("positions");
                        let payments: Value = r.get("payments");
                        let reminders: Value = r.get("reminders");
                        let due_on: Option<String> = r.get("due_on");
                        let debtors: Value = r.get("debtors");
                        let debtor = debtors
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|d| d.get("name").and_then(Value::as_str))
                                    .collect::<Vec<_>>()
                                    .join("; ")
                            })
                            .unwrap_or_default();
                        let overdue = is_overdue(
                            &status,
                            due_on.as_deref(),
                            &reminders,
                            &positions,
                            &payments,
                            &today,
                        );
                        json!({
                            "number": r.get::<String, _>("number"),
                            "debtor": debtor,
                            "amount": total_of(&positions),
                            "open": round2(total_of(&positions) - paid_of(&payments)),
                            "due": due_on,
                            "overdue": if overdue { yes } else { "" },
                            "status": status,
                        })
                    })
                    .collect();
                Ok(ListData {
                    title: title_of(&name, &language),
                    subtitle: None,
                    columns,
                    rows: json!(rows),
                    personal_data: false,
                    purpose: None,
                    person_ids: None,
                })
            }
        },
    );
}

fn register_per_year() {
    let name = json!({ "de": "Bescheide je Jahr", "en": "Notices per year" });
    let columns = json!([
        col("offense", "Tatbestand", "Legal ground", Some(2.5), None),
        col("count", "Bescheide", "Notices", Some(1.0), Some("right")),
        col("amount", "Summe €", "Total €", Some(1.0), Some("right")),
        col("paid", "bezahlt €", "paid €", Some(1.0), Some("right")),
    ]);
    register_list(
        meta("cost-recovery.year")
            .with_description("Mit Summen je Tatbestand", "With totals per legal ground")
            .with_parameters(vec![list_param("year", "Jahr", "Year", "year")]),
        move |auth, _user, params, language, _purpose| {
            let columns = columns.clone();
            let name = name.clone();
            async move {
                let year = params
                    .get("year")
                    .and_then(|v| {
                        v.as_i64()
                            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                    })
                    .unwrap_or_else(|| {
                        chrono::Utc::now()
                            .with_timezone(&chrono_tz::Europe::Berlin)
                            .format("%Y")
                            .to_string()
                            .parse()
                            .unwrap_or(2026)
                    }) as i32;
                let config = load_config(&auth.db.pool).await?;
                let from = format!("{year}-01-01");
                let to = format!("{}-01-01", year + 1);
                let from_at = forga_core::validate::berlin_day_start(&from)?;
                let to_at = forga_core::validate::berlin_day_start(&to)?;
                let excluded: Vec<&str> = ["draft", "review"]
                    .into_iter()
                    .chain(ENDED.iter().copied())
                    .collect();
                let notices = sqlx::query(
                    r#"select offense_key, positions, payments
                       from cost_recovery.notice
                       where alarmed_at >= $1 and alarmed_at < $2
                         and status <> all($3)"#,
                )
                .bind(from_at)
                .bind(to_at)
                .bind(&excluded)
                .fetch_all(&auth.db.pool)
                .await?;
                let mut keys: Vec<String> = notices
                    .iter()
                    .map(|n| n.get::<String, _>("offense_key"))
                    .collect();
                keys.sort();
                keys.dedup();
                let rows: Vec<Value> = keys
                    .into_iter()
                    .map(|key| {
                        let own: Vec<_> = notices
                            .iter()
                            .filter(|n| n.get::<String, _>("offense_key") == key)
                            .collect();
                        let offense_name = config
                            .offense(&key)
                            .map(|o| {
                                if language == "en" && !o.name_en.is_empty() {
                                    o.name_en.clone()
                                } else {
                                    o.name_de.clone()
                                }
                            })
                            .unwrap_or_else(|| key.clone());
                        json!({
                            "offense": offense_name,
                            "count": own.len(),
                            "amount": own.iter().map(|n| total_of(&n.get::<Value, _>("positions"))).sum::<f64>(),
                            "paid": round2(own.iter().map(|n| paid_of(&n.get::<Value, _>("payments"))).sum::<f64>()),
                        })
                    })
                    .collect();
                Ok(ListData {
                    title: title_of(&name, &language),
                    subtitle: Some(year.to_string()),
                    columns,
                    rows: json!(rows),
                    personal_data: false,
                    purpose: None,
                    person_ids: None,
                })
            }
        },
    );
}

fn register_fire_alarms() {
    let name = json!({
        "de": "BMA-Fehlalarme je Objekt",
        "en": "Fire alarm system false alarms per object"
    });
    let columns = json!([
        col("object", "Objekt", "Object", Some(2.0), None),
        col("location", "Anschrift", "Address", Some(2.0), None),
        col("count", "Fehlalarme", "False alarms", Some(1.0), Some("right")),
        col("last", "Zuletzt", "Last", None, None),
    ]);
    register_list(
        meta("cost-recovery.fire-alarms").with_parameters(period_params()),
        move |auth, _user, params, language, _purpose| {
            let columns = columns.clone();
            let name = name.clone();
            async move {
                let (from, to) = period_defaults(&params);
                let candidates = load_candidates(&auth.db.pool, &from, &to).await?;
                let alarms: Vec<_> = candidates
                    .into_iter()
                    .filter(|c| {
                        // As before: only incidents assessed as chargeable.
                        c.get("assessment").and_then(Value::as_str) == Some("chargeable")
                            && c.get("suggestedOffense").and_then(Value::as_str)
                                == Some("fire-alarm-system")
                    })
                    .collect();
                let mut order: Vec<String> = Vec::new();
                let mut by_object: std::collections::HashMap<String, Vec<Value>> =
                    std::collections::HashMap::new();
                for a in alarms {
                    let object = a
                        .get("object")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| a.get("location").and_then(Value::as_str))
                        .unwrap_or("")
                        .to_string();
                    if !by_object.contains_key(&object) {
                        order.push(object.clone());
                    }
                    by_object.entry(object).or_default().push(a);
                }
                let mut rows: Vec<Value> = order
                    .into_iter()
                    .map(|object| {
                        let list = by_object.remove(&object).unwrap_or_default();
                        let mut dates: Vec<String> = list
                            .iter()
                            .filter_map(|l| {
                                l.get("alarmedAt")
                                    .and_then(Value::as_str)
                                    .map(|s| s.get(..10).unwrap_or(s).to_string())
                            })
                            .collect();
                        dates.sort();
                        json!({
                            "object": object,
                            "location": list.first().and_then(|l| l.get("location").cloned()).unwrap_or(Value::Null),
                            "count": list.len(),
                            "last": dates.last().cloned(),
                        })
                    })
                    .collect();
                rows.sort_by(|a, b| {
                    b.get("count")
                        .and_then(Value::as_u64)
                        .cmp(&a.get("count").and_then(Value::as_u64))
                });
                Ok(ListData {
                    title: title_of(&name, &language),
                    subtitle: Some(format!("{from} – {to}")),
                    columns,
                    rows: json!(rows),
                    personal_data: false,
                    purpose: None,
                    person_ids: None,
                })
            }
        },
    );
}
