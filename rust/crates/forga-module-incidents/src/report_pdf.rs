//! Nest `ReportPdf` / `GET incidents/reports/:id/pdf` — letter PDF via `forga_core::documents`.

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Timelike, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::auth::AuthState;
use forga_core::documents::{self, Block, LetterOptions, PDF_CONTENT_TYPE};
use forga_core::error::ApiResult;
use forga_core::guard::{require_permission, require_user};
use serde::Deserialize;
use serde_json::Value;
use sqlx::Row;
use crate::access::{load_report, READ};
use crate::report_value;
use crate::units::get_unit;

#[derive(Deserialize)]
pub struct PdfQuery {
    lang: Option<String>,
}

pub async fn report_pdf(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<PdfQuery>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let report = load_report(&mut conn, &user, &id).await?;
    drop(conn);

    let language = match query.lang.as_deref() {
        Some("en") => "en",
        Some("de") => "de",
        _ if user.language == "en" => "en",
        _ => "de",
    };
    let dto = crate::write::report_response(&auth, &user, report.id).await?;
    let incident = sqlx::query(
        r#"select dispatch_number, alarm_keyword, alarm_message, location, statistics
           from incidents.incident where id = $1"#,
    )
    .bind(report.incident_id)
    .fetch_one(&auth.db.pool)
    .await?;

    let brigade = sqlx::query_scalar::<_, Value>(r#"select value from core.setting where section = 'brigade'"#)
        .fetch_optional(&auth.db.pool)
        .await?
        .unwrap_or(serde_json::json!({}));
    let brigade_name = brigade
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Feuerwehr")
        .to_string();

    let t = texts(language);
    let department = if let Some(dept_id) = &report.department_id {
        sqlx::query_scalar::<_, String>("select name from masterdata.department where id::text = $1")
            .bind(dept_id)
            .fetch_optional(&auth.db.pool)
            .await?
            .unwrap_or_default()
    } else if let Some(unit) = get_unit(report.unit.as_deref()) {
        if language == "en" {
            unit.label.1.to_string()
        } else {
            unit.label.0.to_string()
        }
    } else {
        report.unit.clone().unwrap_or_default()
    };

    let keyword_name: Option<Value> = sqlx::query_scalar(
        r#"select name from incidents.alarm_keyword where key = $1"#,
    )
    .bind(incident.get::<String, _>("alarm_keyword"))
    .fetch_optional(&auth.db.pool)
    .await?;
    let keyword_label = keyword_name
        .as_ref()
        .and_then(|n| n.get(language).and_then(Value::as_str))
        .unwrap_or("");

    let author = match &report.author_person_id {
        Some(pid) => {
            let row = sqlx::query("select first_name, last_name from masterdata.person where id::text = $1")
                .bind(pid)
                .fetch_optional(&auth.db.pool)
                .await?;
            row.map(|r| format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")))
                .unwrap_or_default()
        }
        None => String::new(),
    };

    let location: Value = incident.get("location");
    let location_text = [
        location.get("street").and_then(Value::as_str).unwrap_or(""),
        location.get("houseNumber").and_then(Value::as_str).unwrap_or(""),
        location.get("postalCode").and_then(Value::as_str).unwrap_or(""),
        location.get("city").and_then(Value::as_str).unwrap_or(""),
        location.get("district").and_then(Value::as_str).unwrap_or(""),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" ");

    let status = dto.get("status").and_then(Value::as_str).unwrap_or("draft");
    let status_name = t.status.get(status).copied().unwrap_or(status);
    let role_label = if report.primary {
        t.primary
    } else {
        t.secondary
    };
    let subtitle = if report.unit.is_some() && !report.primary {
        format!("{department} · {status_name}")
    } else {
        format!("{department} · {role_label} · {status_name}")
    };

    let times = dto.get("times").cloned().unwrap_or(serde_json::json!({}));
    let mut blocks = vec![
        Block::Title((t.title)(&report.number)),
        Block::Small(subtitle),
        Block::Heading(t.incident.to_string()),
        Block::KeyValue(vec![
            (t.dispatch_number.to_string(), incident.get::<String, _>("dispatch_number")),
            (
                t.keyword.to_string(),
                [incident.get::<String, _>("alarm_keyword").as_str(), keyword_label]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" – "),
            ),
            (t.alarm_message.to_string(), incident.get::<String, _>("alarm_message")),
            (
                t.location.to_string(),
                [location_text.as_str(), location.get("object").and_then(Value::as_str).unwrap_or("")]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · "),
            ),
            (t.author.to_string(), author),
            (
                t.commander.to_string(),
                dto.get("incidentCommander").and_then(Value::as_str).unwrap_or("").to_string(),
            ),
        ]),
        Block::Heading(t.times.to_string()),
        Block::KeyValue(vec![
            (t.alarmed_at.to_string(), fmt_dt(times.get("alarmedAt").and_then(Value::as_str), language, t.none)),
            (t.departed_at.to_string(), fmt_dt(times.get("departedAt").and_then(Value::as_str), language, t.none)),
            (t.arrived_at.to_string(), fmt_dt(times.get("arrivedAt").and_then(Value::as_str), language, t.none)),
            (t.ended_at.to_string(), fmt_dt(times.get("endedAt").and_then(Value::as_str), language, t.none)),
            (t.returned_at.to_string(), fmt_dt(times.get("returnedAt").and_then(Value::as_str), language, t.none)),
        ]),
    ];

    // Imported reports have no author: the row is left out instead of showing an empty value.
    for block in &mut blocks {
        if let Block::KeyValue(rows) = block {
            rows.retain(|(label, value)| !(label == t.author && value.trim().is_empty()));
        }
    }

    let personnel = dto.get("personnel").and_then(Value::as_array).cloned().unwrap_or_default();
    blocks.push(Block::Heading(format!("{} ({})", t.personnel, personnel.len())));
    if personnel.is_empty() {
        blocks.push(Block::Paragraph(t.none.to_string()));
    } else {
        let mut rows = Vec::new();
        for p in &personnel {
            let name = if let Some(pid) = p.get("personId").and_then(Value::as_str) {
                let row = sqlx::query("select first_name, last_name from masterdata.person where id::text = $1")
                    .bind(pid)
                    .fetch_optional(&auth.db.pool)
                    .await?;
                row.map(|r| format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")))
                    .unwrap_or_else(|| pid.to_string())
            } else {
                format!(
                    "{} ({})",
                    p.get("guestName").and_then(Value::as_str).unwrap_or(""),
                    t.guest
                )
            };
            let place = if let Some(standby) = p.get("standbyStationId").and_then(Value::as_str) {
                let station = sqlx::query_scalar::<_, String>("select name from masterdata.station where id::text = $1")
                    .bind(standby)
                    .fetch_optional(&auth.db.pool)
                    .await?
                    .unwrap_or_default();
                format!("{} {station}", t.standby)
            } else if let Some(vid) = p.get("vehicleId").and_then(Value::as_str) {
                sqlx::query_scalar::<_, String>("select designation from masterdata.vehicle where id::text = $1")
                    .bind(vid)
                    .fetch_optional(&auth.db.pool)
                    .await?
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let function = p.get("function").and_then(Value::as_str).unwrap_or("");
            let hours = p
                .get("compensation")
                .and_then(|c| c.get("hours"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let hours_s = if language == "de" {
                format!("{hours}").replace('.', ",")
            } else {
                format!("{hours}")
            };
            let breathing = if p.get("breathingApparatus").and_then(Value::as_bool) == Some(true) {
                p.get("breathingMinutes")
                    .and_then(Value::as_i64)
                    .map(|m| format!("{m}′"))
                    .unwrap_or_else(|| t.yes.to_string())
            } else {
                String::new()
            };
            rows.push(vec![
                name,
                place,
                function.to_string(),
                fmt_clock(p.get("from").and_then(Value::as_str)),
                fmt_clock(p.get("to").and_then(Value::as_str)),
                hours_s,
                breathing,
            ]);
        }
        blocks.push(Block::Table {
            headers: vec![
                t.name.to_string(),
                t.place.to_string(),
                t.function.to_string(),
                t.from.to_string(),
                t.to.to_string(),
                t.hours.to_string(),
                t.breathing.to_string(),
            ],
            rows,
        });
    }

    blocks.push(Block::Heading(t.narrative.to_string()));
    push_paragraph(&mut blocks, t.situation, dto.get("situation").and_then(Value::as_str).unwrap_or(""));
    push_paragraph(&mut blocks, t.actions, dto.get("actions").and_then(Value::as_str).unwrap_or(""));
    push_paragraph(&mut blocks, t.cause, dto.get("cause").and_then(Value::as_str).unwrap_or(""));
    push_paragraph(&mut blocks, t.equipment, dto.get("equipment").and_then(Value::as_str).unwrap_or(""));

    if report.primary {
        blocks.push(Block::Heading(t.statistics.to_string()));
        let statistics: Option<Value> = incident.get("statistics");
        blocks.push(statistics_block(statistics.as_ref(), &t));
    }

    // Vehicles, involved parties and other agencies like the report PDF of Nest.
    let ex = crate::incident_export::pdf_labels(language);
    let vehicles = dto.get("vehicles").and_then(Value::as_array).cloned().unwrap_or_default();
    if !vehicles.is_empty() {
        let mut rows = Vec::new();
        for v in &vehicles {
            let designation = match v.get("vehicleId").and_then(Value::as_str) {
                Some(vid) => sqlx::query_scalar::<_, String>("select designation from masterdata.vehicle where id::text = $1")
                    .bind(vid)
                    .fetch_optional(&auth.db.pool)
                    .await?
                    .unwrap_or_default(),
                None => String::new(),
            };
            rows.push(vec![
                designation,
                fmt_dt(v.get("departedAt").and_then(Value::as_str), language, ""),
                fmt_dt(v.get("returnedAt").and_then(Value::as_str), language, ""),
                v.get("kilometres").and_then(Value::as_i64).map(|k| k.to_string()).unwrap_or_default(),
            ]);
        }
        blocks.push(Block::Heading(ex.vehicles.to_string()));
        blocks.push(Block::Table {
            headers: vec![ex.vehicle.to_string(), t.departed_at.to_string(), t.returned_at.to_string(), ex.kilometres.to_string()],
            rows,
        });
    }
    let parties = dto.get("involvedParties").and_then(Value::as_array).cloned().unwrap_or_default();
    if !parties.is_empty() {
        let text = |p: &Value, k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        blocks.push(Block::Heading(ex.parties.to_string()));
        blocks.push(Block::Table {
            headers: vec![ex.role.to_string(), t.name.to_string(), ex.address.to_string()],
            rows: parties
                .iter()
                .map(|p| {
                    let city = [text(p, "postalCode"), text(p, "city")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ");
                    let address = [text(p, "street"), city].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", ");
                    vec![(ex.role_label)(&text(p, "role")), text(p, "name"), address]
                })
                .collect(),
        });
    }
    let agencies = dto.get("otherAgencies").and_then(Value::as_array).cloned().unwrap_or_default();
    if !agencies.is_empty() {
        let number = |a: &Value, k: &str| a.get(k).and_then(Value::as_i64).map(|n| n.to_string()).unwrap_or_default();
        blocks.push(Block::Heading(ex.agencies.to_string()));
        blocks.push(Block::Table {
            headers: vec![ex.organization.to_string(), ex.forces.to_string(), ex.vehicles.to_string(), String::new()],
            rows: agencies
                .iter()
                .map(|a| vec![a.get("organization").and_then(Value::as_str).unwrap_or("").to_string(), number(a, "forces"), number(a, "vehicles"), a.get("notes").and_then(Value::as_str).unwrap_or("").to_string()])
                .collect(),
        });
    }

    let dispatch = incident.get::<String, _>("dispatch_number");
    let title = format!("{} · {dispatch}", (t.title)(&report.number));
    let today = Utc::now().with_timezone(&Berlin).format("%d.%m.%Y").to_string();
    let pdf = documents::render_letter_pdf(&LetterOptions {
        title: title.clone(),
        brigade: brigade_name,
        language: language.to_string(),
        date_label: today,
        blocks,
        attachments: vec![],
    });
    let mut file_name = format!(
        "{}_{dispatch}_{}.pdf",
        if language == "de" {
            "Einsatzbericht"
        } else {
            "Incident-report"
        },
        report.number
    );
    file_name = file_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect();
    Ok(documents::file_response(pdf, PDF_CONTENT_TYPE, &file_name, true))
}

fn push_paragraph(blocks: &mut Vec<Block>, label: &str, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    blocks.push(Block::BoldParagraph(label.to_string()));
    blocks.push(Block::Paragraph(text.to_string()));
}

pub(crate) fn statistics_block(statistics: Option<&Value>, t: &Texts<'_>) -> Block {
    let Some(s) = statistics else {
        return Block::Paragraph(t.no_statistics.to_string());
    };
    let main = s.get("mainType").and_then(Value::as_str).unwrap_or("");
    let own = s.get("ownMunicipality").and_then(Value::as_bool).unwrap_or(false);
    let mut rows = vec![(
        t.main_types.get(main).copied().unwrap_or(main).to_string(),
        if own { t.place_own } else { t.place_overland }.to_string(),
    )];
    if let Some(size) = s.get("fireSize").and_then(Value::as_str) {
        rows.push((
            t.fire_size.to_string(),
            t.fire_sizes.get(size).copied().unwrap_or(size).to_string(),
        ));
    }
    if let Some(cat) = s.get("technicalCategory").and_then(Value::as_str) {
        rows.push((
            t.technical_category.to_string(),
            t.technical.get(cat).copied().unwrap_or(cat).to_string(),
        ));
    }
    if let Some(fa) = s.get("falseAlarmType").and_then(Value::as_str) {
        rows.push((
            t.false_alarm_type.to_string(),
            t.false_alarm.get(fa).copied().unwrap_or(fa).to_string(),
        ));
    }
    let mut flags = Vec::new();
    if s.get("vehicleFire").and_then(Value::as_bool) == Some(true) {
        flags.push(t.flag_vehicle_fire);
    }
    if s.get("trafficAccident").and_then(Value::as_bool) == Some(true) {
        flags.push(t.flag_traffic);
    }
    if s.get("disasterPreAlarm").and_then(Value::as_bool) == Some(true) {
        flags.push(t.flag_pre_alarm);
    }
    if s.get("disasterOperation").and_then(Value::as_bool) == Some(true) {
        flags.push(t.flag_operation);
    }
    if !flags.is_empty() {
        rows.push((String::new(), flags.join(", ")));
    }
    let rescued = s.get("rescued").and_then(Value::as_i64).unwrap_or(0);
    let smoke = s.get("rescuedSmokeInhalation").and_then(Value::as_i64).unwrap_or(0);
    if rescued > 0 {
        let mut text = rescued.to_string();
        if smoke > 0 {
            text.push_str(&format!(" ({} {smoke})", t.rescued_smoke));
        }
        rows.push((t.rescued.to_string(), text));
    }
    let dead = s.get("dead").and_then(Value::as_i64).unwrap_or(0);
    if dead > 0 {
        rows.push((t.dead.to_string(), dead.to_string()));
    }
    let animals = s.get("animalsRescued").and_then(Value::as_i64).unwrap_or(0);
    if animals > 0 {
        rows.push((t.animals.to_string(), animals.to_string()));
    }
    Block::KeyValue(rows)
}

fn fmt_dt(iso: Option<&str>, _lang: &str, none: &str) -> String {
    let Some(iso) = iso else {
        return none.to_string();
    };
    let Ok(dt) = DateTime::parse_from_rfc3339(iso) else {
        return none.to_string();
    };
    dt.with_timezone(&Berlin).format("%d.%m.%Y %H:%M").to_string()
}

fn fmt_clock(iso: Option<&str>) -> String {
    let Some(iso) = iso else {
        return String::new();
    };
    let Ok(dt) = DateTime::parse_from_rfc3339(iso) else {
        return String::new();
    };
    let local = dt.with_timezone(&Berlin);
    format!("{:02}:{:02}", local.hour(), local.minute())
}

pub(crate) struct Texts<'a> {
    pub(crate) title: fn(&str) -> String,
    pub(crate) primary: &'a str,
    pub(crate) secondary: &'a str,
    pub(crate) incident: &'a str,
    pub(crate) dispatch_number: &'a str,
    pub(crate) keyword: &'a str,
    pub(crate) alarm_message: &'a str,
    pub(crate) location: &'a str,
    pub(crate) author: &'a str,
    pub(crate) commander: &'a str,
    pub(crate) times: &'a str,
    pub(crate) alarmed_at: &'a str,
    pub(crate) departed_at: &'a str,
    pub(crate) arrived_at: &'a str,
    pub(crate) ended_at: &'a str,
    pub(crate) returned_at: &'a str,
    pub(crate) personnel: &'a str,
    pub(crate) name: &'a str,
    pub(crate) place: &'a str,
    pub(crate) function: &'a str,
    pub(crate) from: &'a str,
    pub(crate) to: &'a str,
    pub(crate) hours: &'a str,
    pub(crate) breathing: &'a str,
    pub(crate) standby: &'a str,
    pub(crate) guest: &'a str,
    pub(crate) narrative: &'a str,
    pub(crate) situation: &'a str,
    pub(crate) actions: &'a str,
    pub(crate) cause: &'a str,
    pub(crate) equipment: &'a str,
    pub(crate) statistics: &'a str,
    pub(crate) no_statistics: &'a str,
    pub(crate) none: &'a str,
    pub(crate) yes: &'a str,
    pub(crate) status: std::collections::HashMap<&'a str, &'a str>,
    pub(crate) main_types: std::collections::HashMap<&'a str, &'a str>,
    pub(crate) place_own: &'a str,
    pub(crate) place_overland: &'a str,
    pub(crate) fire_size: &'a str,
    pub(crate) fire_sizes: std::collections::HashMap<&'a str, &'a str>,
    pub(crate) technical_category: &'a str,
    pub(crate) technical: std::collections::HashMap<&'a str, &'a str>,
    pub(crate) false_alarm_type: &'a str,
    pub(crate) false_alarm: std::collections::HashMap<&'a str, &'a str>,
    pub(crate) rescued: &'a str,
    pub(crate) rescued_smoke: &'a str,
    pub(crate) dead: &'a str,
    pub(crate) animals: &'a str,
    pub(crate) flag_vehicle_fire: &'a str,
    pub(crate) flag_traffic: &'a str,
    pub(crate) flag_pre_alarm: &'a str,
    pub(crate) flag_operation: &'a str,
}

pub(crate) fn texts(language: &str) -> Texts<'static> {
    use std::collections::HashMap;
    if language == "en" {
        Texts {
            title: |n| format!("Incident report {n}"),
            primary: "Primary report",
            secondary: "Secondary report",
            incident: "Incident",
            dispatch_number: "Dispatch number",
            keyword: "Keyword",
            alarm_message: "Alarm message",
            location: "Location",
            author: "Author",
            commander: "Incident commander",
            times: "Times",
            alarmed_at: "Alarm",
            departed_at: "Departure",
            arrived_at: "Arrival",
            ended_at: "End of operation",
            returned_at: "Ready again",
            personnel: "Personnel",
            name: "Name",
            place: "Vehicle / standby",
            function: "Function",
            from: "from",
            to: "until",
            hours: "Hrs.",
            breathing: "BA",
            standby: "Standby",
            guest: "Guest",
            narrative: "Situation and course",
            situation: "Situation on arrival",
            actions: "Actions / course",
            cause: "Cause",
            equipment: "Equipment and material",
            statistics: "Statistics",
            no_statistics: "No statistics entered.",
            none: "–",
            yes: "yes",
            status: HashMap::from([
                ("draft", "Draft"),
                ("review", "For review"),
                ("released-compensation", "Released for compensation"),
                ("released-billing", "Released for billing"),
            ]),
            main_types: HashMap::from([
                ("fire", "Fire / explosion"),
                ("technical-assistance", "Technical assistance"),
                ("false-alarm", "False alarm"),
                ("other", "Other"),
            ]),
            place_own: "own municipality",
            place_overland: "assistance elsewhere",
            fire_size: "Fire size",
            fire_sizes: HashMap::from([
                ("small-a", "Small fire A"),
                ("small-b", "Small fire B"),
                ("medium", "Medium fire"),
                ("large", "Large fire"),
            ]),
            technical_category: "Technical assistance",
            technical: HashMap::from([
                ("rescue-persons", "Rescue of persons"),
                ("hazardous-materials", "Hazardous materials"),
                ("oil-trace", "Oil trace"),
                ("animal-rescue", "Animal rescue"),
                ("insects", "Insects"),
                ("flood-weather", "Flood / severe weather"),
                ("storm", "Storm"),
                ("other", "Other technical assistance"),
            ]),
            false_alarm_type: "False alarm",
            false_alarm: HashMap::from([
                ("good-faith", "in good faith"),
                ("malicious", "malicious"),
                ("fire-alarm-system", "Fire alarm system"),
            ]),
            rescued: "Rescued persons",
            rescued_smoke: "thereof smoke inhalation",
            dead: "Dead",
            animals: "Rescued animals",
            flag_vehicle_fire: "Vehicle fire",
            flag_traffic: "Traffic accident",
            flag_pre_alarm: "Disaster pre-alarm",
            flag_operation: "Disaster operation",
        }
    } else {
        Texts {
            title: |n| format!("Einsatzbericht {n}"),
            primary: "Hauptbericht",
            secondary: "Nebenbericht",
            incident: "Einsatz",
            dispatch_number: "Leitstellennummer",
            keyword: "Stichwort",
            alarm_message: "Meldebild",
            location: "Einsatzort",
            author: "Verfasser",
            commander: "Einsatzleiter",
            times: "Zeiten",
            alarmed_at: "Alarmierung",
            departed_at: "Ausrücken",
            arrived_at: "Eintreffen",
            ended_at: "Einsatzende",
            returned_at: "Einsatzbereit",
            personnel: "Personal",
            name: "Name",
            place: "Fahrzeug / Bereitschaft",
            function: "Funktion",
            from: "von",
            to: "bis",
            hours: "Std.",
            breathing: "AS",
            standby: "Bereitschaft",
            guest: "Gast",
            narrative: "Lage und Verlauf",
            situation: "Lage bei Eintreffen",
            actions: "Maßnahmen / Verlauf",
            cause: "Ursache",
            equipment: "Geräte und Material",
            statistics: "Statistik",
            no_statistics: "Keine Statistikmerkmale erfasst.",
            none: "–",
            yes: "ja",
            status: HashMap::from([
                ("draft", "Entwurf"),
                ("review", "Zur Prüfung"),
                ("released-compensation", "Freigabe Entschädigung"),
                ("released-billing", "Freigabe Abrechnung"),
            ]),
            main_types: HashMap::from([
                ("fire", "Brand / Explosion"),
                ("technical-assistance", "Technische Hilfe"),
                ("false-alarm", "Fehlalarm"),
                ("other", "Sonstiges"),
            ]),
            place_own: "eigene Gemeinde",
            place_overland: "Überlandhilfe",
            fire_size: "Brandgröße",
            fire_sizes: HashMap::from([
                ("small-a", "Kleinbrand A"),
                ("small-b", "Kleinbrand B"),
                ("medium", "Mittelbrand"),
                ("large", "Großbrand"),
            ]),
            technical_category: "Technische Hilfe",
            technical: HashMap::from([
                ("rescue-persons", "Menschenrettung"),
                ("hazardous-materials", "Gefahrstoff"),
                ("oil-trace", "Ölspur"),
                ("animal-rescue", "Tierrettung"),
                ("insects", "Insekten"),
                ("flood-weather", "Hochwasser / Unwetter"),
                ("storm", "Sturm"),
                ("other", "sonstige Technische Hilfe"),
            ]),
            false_alarm_type: "Fehlalarm",
            false_alarm: HashMap::from([
                ("good-faith", "in gutem Glauben"),
                ("malicious", "böswillig"),
                ("fire-alarm-system", "Brandmeldeanlage"),
            ]),
            rescued: "Gerettete Personen",
            rescued_smoke: "davon Rauchgas",
            dead: "Tote",
            animals: "Gerettete Tiere",
            flag_vehicle_fire: "Fahrzeugbrand",
            flag_traffic: "Verkehrsunfall",
            flag_pre_alarm: "Katastrophen-Voralarm",
            flag_operation: "Katastrophen-Einsatz",
        }
    }
}
