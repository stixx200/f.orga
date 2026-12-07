//! Involved parties as third-party source (Nest `InvolvedParties` / `incidents.involved-parties`).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::person_data::{Language, PersonDataBlock, PersonDataSection};
use forga_core::third_party::{EraseOutcome, SourceRegistration};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

const SOURCE: &str = "incidents.involved-parties";

fn role_label(role: &str, language: Language) -> &'static str {
    match (role, language) {
        ("injured-party", Language::En) => "Injured party",
        ("injured-party", _) => "Geschädigte/r",
        ("causer", Language::En) => "Causer",
        ("causer", _) => "Verursacher/in",
        ("witness", Language::En) => "Witness",
        ("witness", _) => "Zeuge/Zeugin",
        ("owner", Language::En) => "Owner",
        ("owner", _) => "Eigentümer/in",
        ("vehicle-keeper", Language::En) => "Vehicle keeper",
        ("vehicle-keeper", _) => "Fahrzeughalter/in",
        ("caller", Language::En) => "Caller",
        ("caller", _) => "Anrufer/in",
        (_, Language::En) => "Other",
        (_, _) => "Sonstige",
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

pub fn register_third_party() {
    SourceRegistration::new(SOURCE, "incidents")
        .search(|pool, query, language| async move {
            let like = like_pattern(&query);
            let rows = sqlx::query(
                r#"select p.id, p.name, p.street, p.postal_code, p.city, p.phone, p.license_plate, p.role,
                          i.dispatch_number, i.alarm_keyword, i.alarmed_at,
                          coalesce(nullif(k.name->>'en', ''), nullif(k.name->>'de', ''), i.alarm_keyword) as keyword_en,
                          coalesce(nullif(k.name->>'de', ''), i.alarm_keyword) as keyword_de
                   from incidents.involved_party p
                   join incidents.report r on r.id = p.report_id
                   join incidents.incident i on i.id = r.incident_id
                   left join incidents.alarm_keyword k on k.key = i.alarm_keyword
                   where p.name <> ''
                     and (p.name ilike $1 escape '\' or p.street ilike $1 escape '\'
                          or p.city ilike $1 escape '\' or p.license_plate ilike $1 escape '\'
                          or p.phone ilike $1 escape '\')
                   order by i.alarmed_at desc
                   limit 100"#,
            )
            .bind(&like)
            .fetch_all(&pool)
            .await?;
            let de = language != Language::En;
            Ok(rows
                .into_iter()
                .map(|r| {
                    let keyword = if de {
                        r.get::<String, _>("keyword_de")
                    } else {
                        r.get::<String, _>("keyword_en")
                    };
                    let alarm = r.get::<String, _>("alarm_keyword");
                    let label = if keyword != alarm {
                        format!("{alarm} {keyword}")
                    } else {
                        alarm
                    };
                    let dispatch: String = r.get("dispatch_number");
                    let phone: String = r.get("phone");
                    let plate: String = r.get("license_plate");
                    let details = [phone.as_str(), plate.as_str()]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · ");
                    json!({
                        "id": r.get::<Uuid, _>("id").to_string(),
                        "name": r.get::<String, _>("name"),
                        "address": address(&r.get::<String, _>("street"), &r.get::<String, _>("postal_code"), &r.get::<String, _>("city")),
                        "reference": format!("{} {dispatch} · {label}", if de { "Einsatz" } else { "Incident" }),
                        "role": role_label(&r.get::<String, _>("role"), language),
                        "date": berlin_day(r.get("alarmed_at")),
                        "details": details,
                    })
                })
                .collect())
        })
        .describe(|pool, ids, ctx| async move {
            if ids.is_empty() {
                return Ok(vec![]);
            }
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            let rows = sqlx::query(
                r#"select p.id, p.name, p.street, p.postal_code, p.city, p.phone, p.license_plate, p.notes, p.role,
                          i.alarm_keyword, i.alarmed_at, i.location,
                          coalesce(nullif(k.name->>'en', ''), nullif(k.name->>'de', ''), i.alarm_keyword) as keyword_en,
                          coalesce(nullif(k.name->>'de', ''), i.alarm_keyword) as keyword_de
                   from incidents.involved_party p
                   join incidents.report r on r.id = p.report_id
                   join incidents.incident i on i.id = r.incident_id
                   left join incidents.alarm_keyword k on k.key = i.alarm_keyword
                   where p.id = any($1)
                   order by i.alarmed_at asc"#,
            )
            .bind(&uuids)
            .fetch_all(&pool)
            .await?;
            if rows.is_empty() {
                return Ok(vec![]);
            }
            let table_rows: Vec<Vec<String>> = rows
                .iter()
                .map(|r| {
                    let keyword = if ctx.language == Language::En {
                        r.get::<String, _>("keyword_en")
                    } else {
                        r.get::<String, _>("keyword_de")
                    };
                    let alarm = r.get::<String, _>("alarm_keyword");
                    let keyword_label = if keyword != alarm {
                        format!("{alarm} {keyword}")
                    } else {
                        alarm
                    };
                    let location: Value = r.get("location");
                    let place = location
                        .get("district")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| location.get("city").and_then(Value::as_str))
                        .unwrap_or("");
                    let mut stored = vec![
                        r.get::<String, _>("name"),
                        address(
                            &r.get::<String, _>("street"),
                            &r.get::<String, _>("postal_code"),
                            &r.get::<String, _>("city"),
                        ),
                    ];
                    let phone: String = r.get("phone");
                    if !phone.is_empty() {
                        stored.push(ctx.t(&format!("Telefon {phone}"), &format!("phone {phone}")));
                    }
                    let plate: String = r.get("license_plate");
                    if !plate.is_empty() {
                        stored.push(ctx.t(&format!("Kennzeichen {plate}"), &format!("licence plate {plate}")));
                    }
                    let notes: String = r.get("notes");
                    if !notes.is_empty() {
                        stored.push(ctx.t(&format!("Notiz: {notes}"), &format!("note: {notes}")));
                    }
                    vec![
                        ctx.date_time_of(r.get("alarmed_at")),
                        keyword_label,
                        place.to_string(),
                        role_label(&r.get::<String, _>("role"), ctx.language).to_string(),
                        stored.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("; "),
                    ]
                })
                .collect();
            Ok(vec![PersonDataSection {
                key: SOURCE.into(),
                title: ctx.t("Einsätze, an denen Sie beteiligt waren", "Incidents you were involved in"),
                activity: "incidents.reports".into(),
                categories: vec![ctx.t(
                    "Name, Anschrift, Telefon, Kennzeichen, Rolle im Einsatz",
                    "Name, address, phone, licence plate, role in the incident",
                )],
                health: false,
                records: vec![],
                labels: vec![],
                blocks: vec![
                    PersonDataBlock::Table {
                        title: None,
                        columns: vec![
                            ctx.t("Alarm", "Alarm"),
                            ctx.t("Stichwort", "Keyword"),
                            ctx.t("Ort", "Place"),
                            ctx.t("Rolle", "Role"),
                            ctx.t("Gespeicherte Angaben zu Ihnen", "Data stored about you"),
                        ],
                        rows: table_rows,
                        summary: vec![],
                    },
                    PersonDataBlock::Text {
                        title: None,
                        text: ctx.t(
                            "Einsatzkräfte und andere Beteiligte sind nicht genannt (Art. 15 Abs. 4 DSGVO). Der Einsatzbericht selbst gehört zur Dokumentation der Feuerwehr.",
                            "Fire fighters and other persons involved are not named (Art. 15(4) GDPR). The incident report itself belongs to the documentation of the brigade.",
                        ),
                    },
                ],
            }])
        })
        .erase(|pool, ids| async move {
            let mut result = HashMap::new();
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            let parties = sqlx::query(
                r#"select p.id, p.name, p.report_id from incidents.involved_party p where p.id = any($1)"#,
            )
            .bind(&uuids)
            .fetch_all(&pool)
            .await?;
            for party in parties {
                let id: Uuid = party.get("id");
                let name: String = party.get("name");
                let report_id: Uuid = party.get("report_id");
                if !name.is_empty() {
                    scrub_report(&pool, report_id, &name).await?;
                }
                sqlx::query(
                    r#"update incidents.involved_party
                       set name = '', street = '', postal_code = '', city = '', phone = '', license_plate = '', notes = ''
                       where id = $1"#,
                )
                .bind(id)
                .execute(&pool)
                .await?;
                result.insert(
                    id.to_string(),
                    EraseOutcome { outcome: "anonymized", code: None },
                );
            }
            Ok(result)
        })
        .register();
}

async fn scrub_report(pool: &PgPool, report_id: Uuid, name: &str) -> Result<(), sqlx::Error> {
    let name_lc = name.trim().to_lowercase();
    let revisions = sqlx::query(r#"select id, content from incidents.report_revision where report_id = $1"#)
        .bind(report_id)
        .fetch_all(pool)
        .await?;
    for rev in revisions {
        let id: Uuid = rev.get("id");
        let mut content: Value = rev.get("content");
        let Some(parties) = content.get_mut("involvedParties").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut changed = false;
        for party in parties.iter_mut() {
            let matches = party
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.trim().to_lowercase() == name_lc);
            if !matches {
                continue;
            }
            if let Some(obj) = party.as_object_mut() {
                for key in ["name", "street", "postalCode", "city", "phone", "licensePlate", "notes"] {
                    obj.insert(key.into(), json!(""));
                }
                changed = true;
            }
        }
        if changed {
            sqlx::query(r#"update incidents.report_revision set content = $2 where id = $1"#)
                .bind(id)
                .bind(&content)
                .execute(pool)
                .await?;
        }
    }
    // History entries that name the person under this report's parties.
    sqlx::query(
        r#"delete from core.history
           where entity = 'incidents.involved_party' and parent_entity = 'incidents.report' and parent_id = $1
             and (changes::text ilike $2)"#,
    )
    .bind(report_id.to_string())
    .bind(format!("%{}%", name.replace('%', "\\%").replace('_', "\\_")))
    .execute(pool)
    .await?;
    Ok(())
}
