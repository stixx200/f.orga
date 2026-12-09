//! Nest `RetentionExport`: ZIP for an archive offer with list PDF, CSV, JSON and one PDF (+ attachments)
//! per record. Layout is pragmatic (same as other letter PDFs); structure matches Nest.

use std::collections::{HashMap, HashSet};
use std::io::Write;

use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

use crate::documents::{self, Block, LetterOptions};
use crate::error::{ApiResult, ForgaError};
use crate::retention;
use axum::http::StatusCode;

struct Field {
    label_de: &'static str,
    label_en: &'static str,
    value: String,
}

struct ExportRecord {
    title: String,
    fields: Vec<Field>,
    data: Value,
    /// `(owner_type, owner_id)` for `core.attachment`.
    attachments: Vec<(String, String)>,
    /// Module-owned files (e.g. issued notice PDF).
    files: Vec<(String, Vec<u8>)>,
}

struct Texts {
    list: &'static str,
    list_subtitle: fn(&str, &str) -> String,
    overview: &'static str,
    list_file: &'static str,
    data: &'static str,
    record: &'static str,
    attachments: &'static str,
    col_number: &'static str,
    col_category: &'static str,
    col_record: &'static str,
    col_due: &'static str,
    col_reason: &'static str,
    col_attachments: &'static str,
    col_folder: &'static str,
    all_data: &'static str,
    no_record: &'static str,
}

fn texts(language: &str) -> Texts {
    if language == "en" {
        Texts {
            list: "List of records offered",
            list_subtitle: |archive, date| format!("Offered to: {archive} · {date}"),
            overview: "overview.csv",
            list_file: "offer-list.pdf",
            data: "data.json",
            record: "record.pdf",
            attachments: "attachments",
            col_number: "No.",
            col_category: "Category",
            col_record: "Record",
            col_due: "Due since",
            col_reason: "Reason",
            col_attachments: "Attachments",
            col_folder: "Folder",
            all_data: "All stored data",
            no_record: "The record no longer exists in f.orga.",
        }
    } else {
        Texts {
            list: "Anbietungsverzeichnis",
            list_subtitle: |archive, date| format!("Angeboten an: {archive} · {date}"),
            overview: "uebersicht.csv",
            list_file: "anbietungsverzeichnis.pdf",
            data: "daten.json",
            record: "datensatz.pdf",
            attachments: "anhaenge",
            col_number: "Nr.",
            col_category: "Kategorie",
            col_record: "Datensatz",
            col_due: "Fällig seit",
            col_reason: "Grund",
            col_attachments: "Anhänge",
            col_folder: "Ordner",
            all_data: "Alle gespeicherten Daten",
            no_record: "Der Datensatz ist in f.orga nicht mehr vorhanden.",
        }
    }
}

/// Nest `flatten`: readable `path: value` lines of nested data.
fn flatten(value: &Value, path: &str, lines: &mut Vec<(String, String)>) {
    match value {
        Value::Array(items) => {
            if items.is_empty() {
                return;
            }
            for (i, item) in items.iter().enumerate() {
                let next = format!("{path}[{}]", i + 1);
                flatten(item, &next, lines);
            }
        }
        Value::Object(obj) => {
            for (key, item) in obj {
                let next = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                flatten(item, &next, lines);
            }
        }
        Value::Null => {}
        Value::String(s) if s.is_empty() => {}
        other => lines.push((path.to_string(), match other {
            Value::String(s) => s.clone(),
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => n.to_string(),
            _ => other.to_string(),
        })),
    }
}

fn safe_name(name: &str) -> String {
    let normalized: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                ' '
            }
        })
        .collect();
    let compact = normalized.split_whitespace().collect::<Vec<_>>().join("-");
    let sliced: String = compact.chars().take(80).collect();
    if sliced.is_empty() {
        "datei".into()
    } else {
        sliced
    }
}

fn equipment_group_key(category_key: &str, type_key: Option<&str>, name: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(category_key.as_bytes());
    hasher.update([0]);
    hasher.update(type_key.unwrap_or("").as_bytes());
    hasher.update([0]);
    hasher.update(name.trim().as_bytes());
    format!("group:{}", hex::encode(hasher.finalize()))
}

fn field_label(f: &Field, language: &str) -> String {
    if language == "en" {
        f.label_en.to_string()
    } else {
        f.label_de.to_string()
    }
}

fn csv_escape(value: &str) -> String {
    if value.contains([';', '"', '\n']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

fn row_string(row: &sqlx::postgres::PgRow, col: &str) -> String {
    row.try_get::<String, _>(col).unwrap_or_default()
}

fn reason_text(reason: &Option<Value>, language: &str) -> String {
    reason
        .as_ref()
        .and_then(|r| r.get(language).or_else(|| r.get("de")).and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

async fn brigade_name(pool: &PgPool) -> String {
    let value: Option<Value> = sqlx::query_scalar(r#"select value from core.setting where section = 'brigade'"#)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    value
        .as_ref()
        .and_then(|v| v.get("name").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

async fn load_attachments(pool: &PgPool, refs: &[(String, String)]) -> Result<Vec<(String, Vec<u8>)>, sqlx::Error> {
    if refs.is_empty() {
        return Ok(vec![]);
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (owner_type, owner_id) in refs {
        let key = format!("{owner_type}|{owner_id}");
        if !seen.insert(key) {
            continue;
        }
        let rows = sqlx::query(
            r#"select file_name, data from core.attachment
               where owner_type = $1 and owner_id = $2
               order by created_at asc"#,
        )
        .bind(owner_type)
        .bind(owner_id)
        .fetch_all(pool)
        .await?;
        for r in rows {
            out.push((r.get::<String, _>("file_name"), r.get::<Vec<u8>, _>("data")));
        }
    }
    Ok(out)
}

fn record_pdf(
    record: Option<&ExportRecord>,
    category: &str,
    label: &str,
    brigade: &str,
    language: &str,
    text: &Texts,
    now_label: &str,
) -> Vec<u8> {
    let mut blocks = vec![Block::Small(category.to_string()), Block::Title(record.map(|r| r.title.as_str()).unwrap_or(label).to_string())];
    if let Some(record) = record {
        let kv: Vec<(String, String)> = record
            .fields
            .iter()
            .filter(|f| !f.value.is_empty())
            .map(|f| (field_label(f, language), f.value.clone()))
            .collect();
        if !kv.is_empty() {
            blocks.push(Block::KeyValue(kv));
        }
        blocks.push(Block::Heading(text.all_data.to_string()));
        let mut flat = Vec::new();
        flatten(&record.data, "", &mut flat);
        if flat.is_empty() {
            blocks.push(Block::Paragraph("–".into()));
        } else {
            blocks.push(Block::KeyValue(flat));
        }
    } else {
        blocks.push(Block::Paragraph(text.no_record.to_string()));
    }
    documents::render_letter_pdf(&LetterOptions {
        title: category.to_string(),
        brigade: brigade.to_string(),
        language: language.to_string(),
        date_label: now_label.to_string(),
        blocks,
        attachments: vec![],
    })
}

fn list_pdf(
    title: &str,
    subtitle: &str,
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
    brigade: &str,
    language: &str,
    now_label: &str,
) -> Vec<u8> {
    documents::render_letter_pdf(&LetterOptions {
        title: title.to_string(),
        brigade: brigade.to_string(),
        language: language.to_string(),
        date_label: now_label.to_string(),
        blocks: vec![
            Block::Title(title.to_string()),
            Block::Small(subtitle.to_string()),
            Block::Table { headers, rows },
        ],
        attachments: vec![],
    })
}

async fn export_persons(pool: &PgPool, ids: &[String]) -> Result<HashMap<String, ExportRecord>, sqlx::Error> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        r#"select id::text as id, first_name, last_name, personnel_number, birth_date::text as birth_date,
                  joined_on::text as joined_on, left_on::text as left_on, exit_reason, status
           from masterdata.person where id::text = any($1)"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    for r in rows {
        let id: String = r.get("id");
        let first: String = r.get("first_name");
        let last: String = r.get("last_name");
        let title = format!("{last}, {first}");
        let personnel: Option<String> = r.get("personnel_number");
        out.insert(
            id.clone(),
            ExportRecord {
                title,
                fields: vec![
                    Field { label_de: "Name", label_en: "Name", value: format!("{last}, {first}") },
                    Field { label_de: "Personalnummer", label_en: "Personnel number", value: personnel.clone().unwrap_or_default() },
                    Field { label_de: "Geburtsdatum", label_en: "Date of birth", value: row_string(&r, "birth_date") },
                    Field { label_de: "Eintritt", label_en: "Joined", value: row_string(&r, "joined_on") },
                    Field { label_de: "Austritt", label_en: "Left", value: row_string(&r, "left_on") },
                    Field { label_de: "Austrittsgrund", label_en: "Reason for leaving", value: r.get::<Option<String>, _>("exit_reason").unwrap_or_default() },
                ],
                data: json!({
                    "person": {
                        "id": id,
                        "firstName": first,
                        "lastName": last,
                        "personnelNumber": personnel,
                        "birthDate": r.get::<Option<String>, _>("birth_date"),
                        "joinedOn": r.get::<Option<String>, _>("joined_on"),
                        "leftOn": r.get::<Option<String>, _>("left_on"),
                        "exitReason": r.get::<Option<String>, _>("exit_reason"),
                        "status": r.get::<String, _>("status"),
                    }
                }),
                attachments: vec![],
                files: vec![],
            },
        );
    }
    Ok(out)
}

async fn export_vehicles(pool: &PgPool, ids: &[String]) -> Result<HashMap<String, ExportRecord>, sqlx::Error> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        r#"select v.id::text as id, v.designation, v.radio_call_sign, v.license_plate, v.year_built,
                  v.commissioned_on::text as commissioned_on, v.decommissioned_on::text as decommissioned_on,
                  v.status, d.name as department, s.name as station
           from masterdata.vehicle v
           join masterdata.department d on d.id = v.department_id
           left join masterdata.station s on s.id = v.station_id
           where v.id::text = any($1)"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    for r in rows {
        let id: String = r.get("id");
        let designation: String = r.get("designation");
        let history: Value = sqlx::query_scalar(
            r#"select coalesce(jsonb_agg(to_jsonb(h) order by h.timestamp), '[]'::jsonb)
               from core.history h where h.entity = 'masterdata.vehicle' and h.entity_id = $1"#,
        )
        .bind(&id)
        .fetch_one(pool)
        .await
        .unwrap_or(json!([]));
        out.insert(
            id.clone(),
            ExportRecord {
                title: designation.clone(),
                fields: vec![
                    Field { label_de: "Bezeichnung", label_en: "Designation", value: designation.clone() },
                    Field { label_de: "Funkrufname", label_en: "Radio call sign", value: r.get::<Option<String>, _>("radio_call_sign").unwrap_or_default() },
                    Field { label_de: "Kennzeichen", label_en: "Licence plate", value: r.get::<Option<String>, _>("license_plate").unwrap_or_default() },
                    Field {
                        label_de: "Baujahr",
                        label_en: "Year built",
                        value: r.get::<Option<i32>, _>("year_built").map(|y| y.to_string()).unwrap_or_default(),
                    },
                    Field { label_de: "In Dienst gestellt", label_en: "Commissioned", value: row_string(&r, "commissioned_on") },
                    Field { label_de: "Außer Dienst gestellt", label_en: "Decommissioned", value: row_string(&r, "decommissioned_on") },
                ],
                data: json!({
                    "vehicle": {
                        "id": id,
                        "designation": designation,
                        "radioCallSign": r.get::<Option<String>, _>("radio_call_sign"),
                        "licensePlate": r.get::<Option<String>, _>("license_plate"),
                        "yearBuilt": r.get::<Option<i32>, _>("year_built"),
                        "commissionedOn": r.get::<Option<String>, _>("commissioned_on"),
                        "decommissionedOn": r.get::<Option<String>, _>("decommissioned_on"),
                        "status": r.get::<String, _>("status"),
                        "department": r.get::<String, _>("department"),
                        "station": r.get::<Option<String>, _>("station"),
                    },
                    "history": history,
                }),
                attachments: vec![],
                files: vec![],
            },
        );
    }
    Ok(out)
}

async fn export_incidents(pool: &PgPool, ids: &[String]) -> Result<HashMap<String, ExportRecord>, sqlx::Error> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        r#"select id::text as id, dispatch_number, alarm_keyword, alarmed_at, alarm_message, location
           from incidents.incident where id::text = any($1)"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    for r in rows {
        let id: String = r.get("id");
        let dispatch: String = r.get("dispatch_number");
        let keyword: String = r.get("alarm_keyword");
        let location: Value = r.get("location");
        let loc = {
            let street = [location.get("street").and_then(Value::as_str), location.get("houseNumber").and_then(Value::as_str)]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let city = [location.get("postalCode").and_then(Value::as_str), location.get("city").and_then(Value::as_str)]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            [Some(street).filter(|s| !s.is_empty()), Some(city).filter(|s| !s.is_empty()), location.get("district").and_then(Value::as_str).map(str::to_string), location.get("object").and_then(Value::as_str).map(str::to_string)]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let reports = sqlx::query(
            r#"select id::text as id, number, situation, actions from incidents.report where incident_id = $1::uuid order by number"#,
        )
        .bind(&id)
        .fetch_all(pool)
        .await?;
        let report_ids: Vec<String> = reports.iter().map(|x| x.get("id")).collect();
        let numbers: Vec<String> = reports.iter().map(|x| x.get("number")).collect();
        let situations: Vec<String> = reports.iter().filter_map(|x| x.get::<Option<String>, _>("situation")).filter(|s| !s.is_empty()).collect();
        let actions: Vec<String> = reports.iter().filter_map(|x| x.get::<Option<String>, _>("actions")).filter(|s| !s.is_empty()).collect();
        let alarmed: DateTime<Utc> = r.get("alarmed_at");
        out.insert(
            id.clone(),
            ExportRecord {
                title: format!("{dispatch} · {keyword}"),
                fields: vec![
                    Field { label_de: "Einsatznummer", label_en: "Incident number", value: dispatch.clone() },
                    Field { label_de: "Stichwort", label_en: "Keyword", value: keyword.clone() },
                    Field { label_de: "Alarm", label_en: "Alarm", value: alarmed.to_rfc3339_opts(chrono::SecondsFormat::Millis, true) },
                    Field { label_de: "Einsatzort", label_en: "Location", value: loc },
                    Field { label_de: "Meldung", label_en: "Alarm message", value: r.get::<Option<String>, _>("alarm_message").unwrap_or_default() },
                    Field { label_de: "Berichte", label_en: "Reports", value: numbers.join(", ") },
                    Field { label_de: "Lage", label_en: "Situation", value: situations.join("\n\n") },
                    Field { label_de: "Maßnahmen", label_en: "Actions", value: actions.join("\n\n") },
                ],
                data: json!({
                    "incident": {
                        "id": id,
                        "dispatchNumber": dispatch,
                        "alarmKeyword": keyword,
                        "alarmedAt": alarmed.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                        "alarmMessage": r.get::<Option<String>, _>("alarm_message"),
                        "location": location,
                    },
                    "reports": reports.iter().map(|rep| json!({
                        "id": rep.get::<String, _>("id"),
                        "number": rep.get::<String, _>("number"),
                        "situation": rep.get::<Option<String>, _>("situation"),
                        "actions": rep.get::<Option<String>, _>("actions"),
                    })).collect::<Vec<_>>(),
                }),
                attachments: report_ids.into_iter().map(|rid| ("incidents.report".into(), rid)).collect(),
                files: vec![],
            },
        );
    }
    Ok(out)
}

async fn export_sessions(pool: &PgPool, ids: &[String]) -> Result<HashMap<String, ExportRecord>, sqlx::Error> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let types: HashMap<String, Value> = sqlx::query(r#"select key, name from training.session_type"#)
        .fetch_all(pool)
        .await
        .unwrap_or_else(crate::error::log_default)
        .into_iter()
        .map(|r| (r.get("key"), r.get("name")))
        .collect();
    let rows = sqlx::query(
        r#"select id::text as id, title, "type", topic, starts_at, ends_at
           from training.session where id::text = any($1)"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    for r in rows {
        let id: String = r.get("id");
        let title: String = r.get("title");
        let type_key: String = r.get("type");
        let type_name = types
            .get(&type_key)
            .and_then(|n| n.get("de").and_then(Value::as_str))
            .unwrap_or(&type_key)
            .to_string();
        let present: i64 = sqlx::query_scalar(
            r#"select count(*) from training.attendance where session_id = $1::uuid and status = 'present'"#,
        )
        .bind(&id)
        .fetch_one(pool)
        .await
        .unwrap_or(0);
        let attendance: Value = sqlx::query_scalar(
            r#"select coalesce(jsonb_agg(to_jsonb(a) order by a.person_id), '[]'::jsonb)
               from training.attendance a where a.session_id = $1::uuid"#,
        )
        .bind(&id)
        .fetch_one(pool)
        .await
        .unwrap_or(json!([]));
        let starts: DateTime<Utc> = r.get("starts_at");
        let ends: DateTime<Utc> = r.get("ends_at");
        out.insert(
            id.clone(),
            ExportRecord {
                title: title.clone(),
                fields: vec![
                    Field { label_de: "Art", label_en: "Kind", value: type_name },
                    Field { label_de: "Beginn", label_en: "Start", value: starts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true) },
                    Field { label_de: "Ende", label_en: "End", value: ends.to_rfc3339_opts(chrono::SecondsFormat::Millis, true) },
                    Field { label_de: "Thema", label_en: "Topic", value: r.get::<Option<String>, _>("topic").unwrap_or_default() },
                    Field { label_de: "Anwesend", label_en: "Present", value: present.to_string() },
                ],
                data: json!({
                    "session": {
                        "id": id,
                        "title": title,
                        "type": type_key,
                        "topic": r.get::<Option<String>, _>("topic"),
                        "startsAt": starts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                        "endsAt": ends.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    },
                    "attendance": attendance,
                }),
                attachments: vec![("training.session".into(), id)],
                files: vec![],
            },
        );
    }
    Ok(out)
}

async fn export_equipment(pool: &PgPool, ids: &[String]) -> Result<HashMap<String, ExportRecord>, sqlx::Error> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        r#"select id::text as id, inventory_number, name, manufacturer, serial_number, status,
                  category_key, type_key, retirement
           from equipment.item where id::text = any($1)"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    for r in rows {
        let id: String = r.get("id");
        let inventory: String = r.get("inventory_number");
        let name: String = r.get("name");
        let category_key: String = r.get("category_key");
        let type_key: Option<String> = r.get("type_key");
        let group = equipment_group_key(&category_key, type_key.as_deref(), &name);
        let retirement: Option<Value> = r.get("retirement");
        let retirement_text = retirement
            .as_ref()
            .map(|v| {
                format!(
                    "{} {}",
                    v.get("date").and_then(Value::as_str).unwrap_or(""),
                    v.get("reason").and_then(Value::as_str).unwrap_or("")
                )
                .trim()
                .to_string()
            })
            .unwrap_or_default();
        let inspections: Value = sqlx::query_scalar(
            r#"select coalesce(jsonb_agg(to_jsonb(i) order by i.date), '[]'::jsonb)
               from equipment.inspection i where i.item_id = $1::uuid"#,
        )
        .bind(&id)
        .fetch_one(pool)
        .await
        .unwrap_or(json!([]));
        let defects: Value = sqlx::query_scalar(
            r#"select coalesce(jsonb_agg(to_jsonb(d) order by d.reported_at), '[]'::jsonb)
               from equipment.defect d where d.item_id = $1::uuid"#,
        )
        .bind(&id)
        .fetch_one(pool)
        .await
        .unwrap_or(json!([]));
        let insp_count = inspections.as_array().map(|a| a.len()).unwrap_or(0);
        let def_count = defects.as_array().map(|a| a.len()).unwrap_or(0);
        let mut attachments = vec![
            ("equipment.item".into(), group.clone()),
            ("equipment.item-document".into(), group),
            ("equipment.vehicle-document".into(), id.clone()),
        ];
        if let Some(arr) = inspections.as_array() {
            for i in arr {
                if let Some(iid) = i.get("id").and_then(Value::as_str) {
                    attachments.push(("equipment.inspection".into(), iid.to_string()));
                }
            }
        }
        if let Some(arr) = defects.as_array() {
            for d in arr {
                if let Some(did) = d.get("id").and_then(Value::as_str) {
                    attachments.push(("equipment.defect".into(), did.to_string()));
                }
            }
        }
        out.insert(
            id.clone(),
            ExportRecord {
                title: format!("{inventory} · {name}"),
                fields: vec![
                    Field { label_de: "Inventarnummer", label_en: "Inventory number", value: inventory.clone() },
                    Field { label_de: "Bezeichnung", label_en: "Name", value: name.clone() },
                    Field { label_de: "Hersteller", label_en: "Manufacturer", value: r.get::<Option<String>, _>("manufacturer").unwrap_or_default() },
                    Field { label_de: "Seriennummer", label_en: "Serial number", value: r.get::<Option<String>, _>("serial_number").unwrap_or_default() },
                    Field { label_de: "Ausgesondert", label_en: "Retired", value: retirement_text },
                    Field { label_de: "Prüfungen", label_en: "Inspections", value: insp_count.to_string() },
                    Field { label_de: "Mängel", label_en: "Defects", value: def_count.to_string() },
                ],
                data: json!({
                    "item": {
                        "id": id,
                        "inventoryNumber": inventory,
                        "name": name,
                        "manufacturer": r.get::<Option<String>, _>("manufacturer"),
                        "serialNumber": r.get::<Option<String>, _>("serial_number"),
                        "status": r.get::<String, _>("status"),
                        "categoryKey": category_key,
                        "typeKey": type_key,
                        "retirement": retirement,
                    },
                    "inspections": inspections,
                    "defects": defects,
                }),
                attachments,
                files: vec![],
            },
        );
    }
    Ok(out)
}

async fn export_notices(pool: &PgPool, ids: &[String]) -> Result<HashMap<String, ExportRecord>, sqlx::Error> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        r#"select id::text as id, number, dispatch_number, alarm_keyword, status, debtors, payments,
                  paid_on::text as paid_on, cancellation, issued_at, created_at, pdf
           from cost_recovery.notice where id::text = any($1)"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    for r in rows {
        let id: String = r.get("id");
        let number: String = r.get("number");
        let dispatch: String = r.get("dispatch_number");
        let debtors: Value = r.get("debtors");
        let debtor_names = debtors
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|d| d.get("name").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let paid_on: Option<String> = r.get("paid_on");
        let cancellation: Option<Value> = r.get("cancellation");
        let payments: Value = r.get("payments");
        let settled = paid_on.clone().or_else(|| {
            cancellation
                .as_ref()
                .and_then(|c| c.get("date").and_then(Value::as_str).map(str::to_string))
        }).unwrap_or_else(|| {
            let issued: Option<DateTime<Utc>> = r.get("issued_at");
            let created: DateTime<Utc> = r.get("created_at");
            issued.unwrap_or(created).with_timezone(&Berlin).format("%Y-%m-%d").to_string()
        });
        let pdf: Option<Vec<u8>> = r.get("pdf");
        let mut data_obj = Map::new();
        data_obj.insert("id".into(), json!(id));
        data_obj.insert("number".into(), json!(number));
        data_obj.insert("dispatchNumber".into(), json!(dispatch));
        data_obj.insert("alarmKeyword".into(), json!(r.get::<Option<String>, _>("alarm_keyword")));
        data_obj.insert("status".into(), json!(r.get::<String, _>("status")));
        data_obj.insert("debtors".into(), debtors);
        data_obj.insert("payments".into(), payments);
        data_obj.insert("paidOn".into(), json!(paid_on));
        data_obj.insert("cancellation".into(), json!(cancellation));
        data_obj.insert("hasPdf".into(), json!(pdf.as_ref().is_some_and(|p| !p.is_empty())));
        let files = pdf
            .filter(|p| !p.is_empty())
            .map(|p| vec![(format!("{number}.pdf"), p)])
            .unwrap_or_default();
        out.insert(
            id.clone(),
            ExportRecord {
                title: format!("{number} · {dispatch}"),
                fields: vec![
                    Field { label_de: "Aktenzeichen", label_en: "File number", value: number },
                    Field {
                        label_de: "Einsatz",
                        label_en: "Incident",
                        value: format!("{dispatch} · {}", r.get::<Option<String>, _>("alarm_keyword").unwrap_or_default()),
                    },
                    Field { label_de: "Status", label_en: "Status", value: r.get::<String, _>("status") },
                    Field { label_de: "Erledigt am", label_en: "Settled on", value: settled },
                    Field { label_de: "Kostenschuldner", label_en: "Debtors", value: debtor_names },
                ],
                data: Value::Object(data_obj),
                attachments: vec![],
                files,
            },
        );
    }
    Ok(out)
}

async fn export_runs(pool: &PgPool, ids: &[String]) -> Result<HashMap<String, ExportRecord>, sqlx::Error> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        r#"select id::text as id, number, "from"::text as period_from, "to"::text as period_to, paid_at
           from compensation.run where id::text = any($1)"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    for r in rows {
        let id: String = r.get("id");
        let number: String = r.get("number");
        let items: Value = sqlx::query_scalar(
            r#"select coalesce(jsonb_agg(to_jsonb(i) order by i.created_at), '[]'::jsonb)
               from compensation.item i where i.run_id = $1::uuid"#,
        )
        .bind(&id)
        .fetch_one(pool)
        .await
        .unwrap_or(json!([]));
        let total: f64 = sqlx::query_scalar::<_, Option<f64>>(
            r#"select coalesce(sum(amount)::float8, 0) from compensation.item where run_id = $1::uuid"#,
        )
        .bind(&id)
        .fetch_one(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or(0.0);
        let paid: Option<DateTime<Utc>> = r.get("paid_at");
        out.insert(
            id.clone(),
            ExportRecord {
                title: number.clone(),
                fields: vec![
                    Field { label_de: "Lauf", label_en: "Run", value: number },
                    Field {
                        label_de: "Zeitraum",
                        label_en: "Period",
                        value: format!("{} – {}", row_string(&r, "period_from"), row_string(&r, "period_to")),
                    },
                    Field {
                        label_de: "Ausgezahlt",
                        label_en: "Paid out",
                        value: paid.map(|p| p.with_timezone(&Berlin).format("%Y-%m-%d").to_string()).unwrap_or_default(),
                    },
                    Field {
                        label_de: "Posten",
                        label_en: "Items",
                        value: items.as_array().map(|a| a.len()).unwrap_or(0).to_string(),
                    },
                    Field { label_de: "Summe", label_en: "Total", value: format!("{total:.2}") },
                ],
                data: json!({ "run": { "id": id, "number": r.get::<String, _>("number"), "from": r.get::<String, _>("period_from"), "to": r.get::<String, _>("period_to") }, "items": items }),
                attachments: vec![],
                files: vec![],
            },
        );
    }
    Ok(out)
}

async fn load_category_exports(pool: &PgPool, category: &str, ids: &[String]) -> Result<HashMap<String, ExportRecord>, sqlx::Error> {
    match category {
        "masterdata.person-core" | "masterdata.person-file" => export_persons(pool, ids).await,
        "masterdata.vehicles-retired" => export_vehicles(pool, ids).await,
        "incidents.incidents" => export_incidents(pool, ids).await,
        "training.sessions" => export_sessions(pool, ids).await,
        "equipment.retired" => export_equipment(pool, ids).await,
        "cost-recovery.notices" => export_notices(pool, ids).await,
        "compensation.runs" => export_runs(pool, ids).await,
        _ => Ok(HashMap::new()),
    }
}

/// Builds the Nest-shaped offer ZIP and returns `(file_name, bytes, count)`.
pub async fn offer_zip(
    pool: &PgPool,
    offer_id: &str,
    language: &str,
    cases: &[sqlx::postgres::PgRow],
) -> ApiResult<(String, Vec<u8>, usize)> {
    if cases.is_empty() {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "retention.offerNotFound"));
    }
    let text = texts(language);
    let now = Utc::now();
    let brigade = brigade_name(pool).await;
    let now_label = now.with_timezone(&Berlin).format("%d.%m.%Y").to_string();

    let mut by_category: HashMap<String, Vec<String>> = HashMap::new();
    for c in cases {
        let category: String = c.get("category");
        let record_id: String = c.get("record_id");
        by_category.entry(category).or_default().push(record_id);
    }
    let mut records: HashMap<String, ExportRecord> = HashMap::new();
    for (category, ids) in &by_category {
        match load_category_exports(pool, category, ids).await {
            Ok(loaded) => {
                for (id, record) in loaded {
                    records.insert(format!("{category}|{id}"), record);
                }
            }
            Err(e) => tracing::warn!(category = %category, error = %e, "retention export category failed"),
        }
    }

    let archive = cases[0].get::<Option<String>, _>("archive").unwrap_or_default();
    let offered_at: Option<DateTime<Utc>> = cases[0].get("offered_at");
    let date = offered_at
        .unwrap_or(now)
        .with_timezone(&Berlin)
        .format("%d.%m.%Y")
        .to_string();

    let mut buffer = Vec::new();
    let mut zip = ZipWriter::new(std::io::Cursor::new(&mut buffer));
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    let mut csv = format!(
        "{};{};{};{};{};{};{}\n",
        text.col_number, text.col_category, text.col_record, text.col_due, text.col_reason, text.col_attachments, text.col_folder
    );
    let mut list_rows: Vec<Vec<String>> = Vec::new();
    let mut json_records: Vec<Value> = Vec::new();

    for (index, c) in cases.iter().enumerate() {
        let n = index + 1;
        let category: String = c.get("category");
        let record_id: String = c.get("record_id");
        let label: String = c.get("label");
        let neutral: String = c.get("neutral_label");
        let due: String = c.get("due_since");
        let reason: Option<Value> = c.get("reason");
        let case_id: uuid::Uuid = c.get("id");
        let category_name = retention::category_label(&category, language);
        let record = records.get(&format!("{category}|{record_id}"));
        let folder = format!("{:03}-{}", n, safe_name(record.map(|r| r.title.as_str()).unwrap_or(&neutral)));
        let mut file_list = Vec::new();
        if let Some(record) = record {
            let mut atts = load_attachments(pool, &record.attachments)
                .await
                .map_err(|e| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("attachments: {e}")))?;
            atts.extend(record.files.iter().cloned());
            file_list = atts;
        }
        let record_title = record.map(|r| r.title.clone()).unwrap_or(label.clone());
        let reason_s = reason_text(&reason, language);
        csv.push_str(&format!(
            "{};{};{};{};{};{};{}\n",
            n,
            csv_escape(&category_name),
            csv_escape(&record_title),
            due,
            csv_escape(&reason_s),
            file_list.len(),
            csv_escape(&folder)
        ));
        list_rows.push(vec![
            n.to_string(),
            category_name.clone(),
            record_title,
            due.clone(),
            reason_s,
            file_list.len().to_string(),
        ]);
        json_records.push(json!({
            "category": category,
            "caseId": case_id.to_string(),
            "recordId": record_id,
            "dueSince": due,
            "data": record.map(|r| r.data.clone()).unwrap_or(Value::Null),
            "attachments": file_list.iter().map(|(n, _)| n).collect::<Vec<_>>(),
        }));

        let pdf = record_pdf(record, &category_name, &label, &brigade, language, &text, &now_label);
        zip.start_file(format!("{folder}/{}", text.record), opts)
            .map_err(|e| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("zip: {e}")))?;
        zip.write_all(&pdf)
            .map_err(|e| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("zip: {e}")))?;

        let mut used = HashSet::new();
        for (file_name, data) in file_list {
            let mut name = safe_name(&file_name);
            while !used.insert(name.clone()) {
                name = format!("{}-{name}", used.len());
            }
            zip.start_file(format!("{folder}/{}/{name}", text.attachments), opts)
                .map_err(|e| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("zip: {e}")))?;
            zip.write_all(&data)
                .map_err(|e| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("zip: {e}")))?;
        }
    }

    let list_headers = vec![
        text.col_number.to_string(),
        text.col_category.to_string(),
        text.col_record.to_string(),
        text.col_due.to_string(),
        text.col_reason.to_string(),
        text.col_attachments.to_string(),
    ];
    let list_bytes = list_pdf(
        text.list,
        &(text.list_subtitle)(&archive, &date),
        list_headers,
        list_rows,
        &brigade,
        language,
        &now_label,
    );
    zip.start_file(text.list_file, opts)
        .map_err(|e| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("zip: {e}")))?;
    zip.write_all(&list_bytes)
        .map_err(|e| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("zip: {e}")))?;

    zip.start_file(text.overview, opts)
        .map_err(|e| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("zip: {e}")))?;
    zip.write_all(csv.as_bytes())
        .map_err(|e| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("zip: {e}")))?;

    let data = json!({
        "format": "forga.export",
        "version": 1,
        "kind": "retention-offer",
        "offerId": offer_id,
        "archive": archive,
        "exportedAt": now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "records": json_records,
    });
    zip.start_file(text.data, opts)
        .map_err(|e| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("zip: {e}")))?;
    zip.write_all(serde_json::to_string_pretty(&data).unwrap_or_default().as_bytes())
        .map_err(|e| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("zip: {e}")))?;

    zip.finish()
        .map_err(|e| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("zip: {e}")))?;

    let day = now.with_timezone(&Berlin).format("%Y-%m-%d");
    let file_name = if language == "en" {
        format!("forga-offer-{day}.zip")
    } else {
        format!("forga-anbietung-{day}.zip")
    };
    Ok((file_name, buffer, cases.len()))
}
