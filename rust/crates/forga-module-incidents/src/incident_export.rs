//! `GET /api/incidents/incidents/{id}/export`: an incident in one of four variants (Nest `IncidentExport`,
//! `report-export-content.ts`): `full` (everything the readers may see, PDF or JSON), `redacted` (data protection),
//! `insurance` (confirmation letter) and `summary` (short report). Every export lands in the audit log, the full one
//! also in the read log of the persons it names.

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::documents::{self, Block, LetterOptions, PDF_CONTENT_TYPE};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_permission, require_user};
use forga_core::validate::invalid;
use regex::Regex;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::access::{self, ReportRow, READ};
use crate::report_pdf::{statistics_block, texts, Texts};
use crate::units::get_unit;

const EXPORT_ACCESS_AREA: &str = "incidents.export";

// ----- texts -----

struct ExportText {
    redacted_title: fn(&str) -> String,
    redacted_note: &'static str,
    summary_title: fn(&str) -> String,
    summary_note: &'static str,
    insurance_title: &'static str,
    date_only: &'static str,
    crew: &'static str,
    crew_columns: [&'static str; 4],
    parties_only: &'static str,
    narrative_note: &'static str,
    narrative_omitted: &'static str,
    redacted_mark: &'static str,
    injured_counts: fn(i64, i64) -> String,
    insurance_intro: fn(&str, &str, &str, &str, &str, &str) -> String,
    insurance_end: fn(&str) -> String,
    insurance_end_other: fn(&str) -> String,
    insurance_vehicles: &'static str,
    insurance_for: &'static str,
    insurance_no_details: &'static str,
    place_date: &'static str,
    signer: &'static str,
    brigade_fallback: &'static str,
    issued: fn(&str) -> String,
    section_report: fn(&str) -> String,
    full_title: fn(&str) -> String,
    full_note: fn(usize) -> String,
}

fn export_text(language: &str) -> ExportText {
    if language == "en" {
        ExportText {
            redacted_title: |d| format!("Incident report {d} (redacted)"),
            redacted_note: "Extract without names, personal times and addresses of persons (data protection).",
            summary_title: |d| format!("Summary of incident {d}"),
            summary_note: "Summary without personnel, times and details about persons.",
            insurance_title: "Confirmation of operation",
            date_only: "Date",
            crew: "Crew (without names)",
            crew_columns: ["No.", "Vehicle / standby", "Function", "BA"],
            parties_only: "Involved parties (roles only)",
            narrative_note: "The free texts were cleaned automatically (names, addresses, phone numbers, e-mail addresses, plates). Please check before passing on.",
            narrative_omitted: "The free texts (situation, actions, cause) are not part of this version.",
            redacted_mark: "[redacted]",
            injured_counts: |i, k| format!("Own forces injured: {i}, killed: {k}"),
            insurance_intro: |brigade, date, time, keyword, place, number| {
                format!("This confirms that the {brigade} was alarmed on {date} at {time} to an operation ({keyword}) and was in action. Location: {place}. Incident number: {number}.")
            },
            insurance_end: |t| format!("The operation ended on the same day at {t}."),
            insurance_end_other: |d| format!("The operation ended on {d}."),
            insurance_vehicles: "Vehicles used",
            insurance_for: "This confirmation is issued for",
            insurance_no_details: "The confirmation contains no details about persons and no description of the course of the operation.",
            place_date: "Place, date",
            signer: "Commander",
            brigade_fallback: "Fire brigade",
            issued: |d| format!("Issued on {d}"),
            section_report: |n| format!("Report {n}"),
            full_title: |d| format!("Incident {d}: full export"),
            full_note: |n| format!("Contains {n} report(s) with all details (personnel, times, parties). Handle confidentially."),
        }
    } else {
        ExportText {
            redacted_title: |d| format!("Einsatzbericht {d} (geschwärzt)"),
            redacted_note: "Auszug ohne Namen, personenbezogene Zeiten und Anschriften von Personen (Datenschutz).",
            summary_title: |d| format!("Kurzbericht Einsatz {d}"),
            summary_note: "Kurzbericht ohne Personal, Zeiten und Angaben zu Personen.",
            insurance_title: "Einsatzbestätigung",
            date_only: "Datum",
            crew: "Besatzung (ohne Namen)",
            crew_columns: ["Nr.", "Fahrzeug / Bereitschaft", "Funktion", "AS"],
            parties_only: "Beteiligte (nur Rollen)",
            narrative_note: "Die Freitexte wurden automatisch bereinigt (Namen, Anschriften, Telefonnummern, E-Mail-Adressen, Kennzeichen). Bitte vor der Weitergabe prüfen.",
            narrative_omitted: "Die Freitexte (Lage, Maßnahmen, Ursache) sind in dieser Fassung nicht enthalten.",
            redacted_mark: "[geschwärzt]",
            injured_counts: |i, k| format!("Verletzte Einsatzkräfte: {i}, getötete: {k}"),
            insurance_intro: |brigade, date, time, keyword, place, number| {
                format!("Hiermit wird bestätigt, dass die {brigade} am {date} um {time} Uhr zu einem Einsatz ({keyword}) alarmiert wurde und im Einsatz war. Einsatzort: {place}. Einsatznummer: {number}.")
            },
            insurance_end: |t| format!("Der Einsatz endete am selben Tag um {t} Uhr."),
            insurance_end_other: |d| format!("Der Einsatz endete am {d}."),
            insurance_vehicles: "Eingesetzte Fahrzeuge",
            insurance_for: "Diese Bestätigung wird ausgestellt für",
            insurance_no_details: "Die Bestätigung enthält keine Angaben zu Personen und keine Beschreibung des Einsatzverlaufs.",
            place_date: "Ort, Datum",
            signer: "Kommandant/in",
            brigade_fallback: "Feuerwehr",
            issued: |d| format!("Ausgestellt am {d}"),
            section_report: |n| format!("Bericht {n}"),
            full_title: |d| format!("Einsatz {d}: Vollständiger Export"),
            full_note: |n| format!("Enthält {n} Bericht(e) mit allen Angaben (Personal, Zeiten, Beteiligte). Vertraulich behandeln."),
        }
    }
}

/// Labels of the report PDF that `Texts` of the single report does not carry.
struct Extra {
    department: &'static str,
    vehicles: &'static str,
    vehicle: &'static str,
    kilometres: &'static str,
    parties: &'static str,
    role: &'static str,
    address: &'static str,
    agencies: &'static str,
    organization: &'static str,
    forces: &'static str,
    restricted: &'static str,
    roles: [(&'static str, &'static str); 7],
}

fn extra(language: &str) -> Extra {
    if language == "en" {
        Extra {
            department: "Department",
            vehicles: "Vehicles",
            vehicle: "Vehicle",
            kilometres: "km",
            parties: "Involved parties",
            role: "Role",
            address: "Address",
            agencies: "Other agencies",
            organization: "Organization",
            forces: "Forces",
            restricted: "(restricted)",
            roles: [
                ("injured-party", "Injured party"),
                ("causer", "Causer"),
                ("witness", "Witness"),
                ("owner", "Owner"),
                ("vehicle-keeper", "Vehicle keeper"),
                ("caller", "Caller"),
                ("other", "Other"),
            ],
        }
    } else {
        Extra {
            department: "Abteilung",
            vehicles: "Fahrzeuge",
            vehicle: "Fahrzeug",
            kilometres: "km",
            parties: "Beteiligte",
            role: "Rolle",
            address: "Anschrift",
            agencies: "Sonstige Kräfte",
            organization: "Organisation",
            forces: "Kräfte",
            restricted: "(eingeschränkt)",
            roles: [
                ("injured-party", "Geschädigte/r"),
                ("causer", "Verursacher/in"),
                ("witness", "Zeuge/Zeugin"),
                ("owner", "Eigentümer/in"),
                ("vehicle-keeper", "Fahrzeughalter/in"),
                ("caller", "Anrufer/in"),
                ("other", "Sonstige"),
            ],
        }
    }
}

/// Labels of the sections of the single report PDF that the export shares.
pub(crate) struct PdfLabels {
    pub vehicles: &'static str,
    pub vehicle: &'static str,
    pub kilometres: &'static str,
    pub parties: &'static str,
    pub role: &'static str,
    pub address: &'static str,
    pub agencies: &'static str,
    pub organization: &'static str,
    pub forces: &'static str,
    pub role_label: fn(&str) -> String,
}

pub(crate) fn pdf_labels(language: &str) -> PdfLabels {
    let x = extra(language);
    let en = language == "en";
    PdfLabels {
        vehicles: x.vehicles,
        vehicle: x.vehicle,
        kilometres: x.kilometres,
        parties: x.parties,
        role: x.role,
        address: x.address,
        agencies: x.agencies,
        organization: x.organization,
        forces: x.forces,
        role_label: if en { |r| role_label(&extra("en"), r).to_string() } else { |r| role_label(&extra("de"), r).to_string() },
    }
}

fn role_label<'a>(x: &'a Extra, role: &'a str) -> &'a str {
    x.roles.iter().find(|(k, _)| *k == role).map(|(_, v)| *v).unwrap_or(role)
}

// ----- data -----

struct ExportIncident {
    dispatch_number: String,
    alarm_keyword: String,
    keyword_name: String,
    alarm_message: String,
    alarmed_at: String,
    location: Value,
    statistics: Option<Value>,
}

struct ExportPerson {
    name: String,
    guest: bool,
    place: String,
    function: String,
    breathing_apparatus: bool,
}

struct ExportParty {
    role: String,
    name: String,
    street: String,
}

struct ExportAgency {
    organization: String,
    forces: Option<i64>,
    vehicles: Option<i64>,
}

struct ExportReport {
    number: String,
    primary: bool,
    owner: String,
    alarmed_at: String,
    ended_at: Option<String>,
    returned_at: String,
    incident_commander: String,
    author: String,
    personnel: Vec<ExportPerson>,
    vehicles: Vec<String>,
    situation: String,
    actions: String,
    cause: String,
    equipment: String,
    parties: Vec<ExportParty>,
    agencies: Vec<ExportAgency>,
    injured: i64,
    killed: i64,
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn location_field(l: &Value, key: &str) -> String {
    s(l, key).to_string()
}

fn join_nonempty(parts: &[String], sep: &str) -> String {
    parts.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join(sep)
}

/// Location without house number, object, addition and coordinates: street, district or city.
fn coarse_location(l: &Value) -> String {
    let second = if s(l, "district").is_empty() { location_field(l, "city") } else { location_field(l, "district") };
    join_nonempty(&[location_field(l, "street"), second], ", ")
}

fn full_location(l: &Value) -> String {
    let street = join_nonempty(&[location_field(l, "street"), location_field(l, "houseNumber")], " ");
    let city = join_nonempty(&[location_field(l, "postalCode"), location_field(l, "city")], " ");
    let mut text = join_nonempty(&[street, city, location_field(l, "district")], ", ");
    if !s(l, "object").is_empty() {
        text.push_str(&format!(" · {}", s(l, "object")));
    }
    text
}

fn parse(iso: &str) -> Option<DateTime<chrono_tz::Tz>> {
    DateTime::parse_from_rfc3339(iso).ok().map(|d| d.with_timezone(&Berlin))
}

/// Date like `toLocaleDateString(…, { dateStyle: 'medium' })`.
fn date(iso: &str, language: &str) -> String {
    match parse(iso) {
        Some(d) if language == "en" => d.format("%d %b %Y").to_string(),
        Some(d) => d.format("%d.%m.%Y").to_string(),
        None => String::new(),
    }
}

fn time(iso: &str) -> String {
    parse(iso).map(|d| d.format("%H:%M").to_string()).unwrap_or_default()
}

fn day_of(iso: &str) -> String {
    parse(iso).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default()
}

fn date_time_short(iso: &str, language: &str) -> String {
    match parse(iso) {
        Some(d) if language == "en" => d.format("%d/%m/%Y, %H:%M").to_string(),
        Some(d) => d.format("%d.%m.%y, %H:%M").to_string(),
        None => String::new(),
    }
}

// ----- cleaning of free texts -----

fn alnum(c: char) -> bool {
    c.is_alphanumeric()
}

/// Replaces the matches of `pattern` that are not glued to letters or digits (the JavaScript version uses lookarounds).
fn replace_bounded(text: &str, pattern: &Regex, mark: &str) -> String {
    let mut out = String::new();
    let mut last = 0;
    for m in pattern.find_iter(text) {
        let before = text[..m.start()].chars().next_back();
        let after = text[m.end()..].chars().next();
        if before.is_some_and(alnum) || after.is_some_and(alnum) {
            continue;
        }
        out.push_str(&text[last..m.start()]);
        out.push_str(mark);
        last = m.end();
    }
    out.push_str(&text[last..]);
    out
}

/// Free text without names, e-mail addresses, phone numbers, street addresses with a house number and vehicle plates.
fn clean_text(text: &str, names: &[String], mark: &str) -> String {
    let mut out = text.to_string();
    let mut words: Vec<String> = names
        .iter()
        .flat_map(|n| n.split(|c: char| c.is_whitespace() || c == ',').map(|w| w.trim().to_string()).collect::<Vec<_>>())
        .filter(|w| w.chars().count() >= 3)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    words.sort_by(|a, b| b.chars().count().cmp(&a.chars().count()).then_with(|| a.cmp(b)));
    for word in words {
        if let Ok(re) = Regex::new(&format!("(?i){}", regex::escape(&word))) {
            out = replace_bounded(&out, &re, mark);
        }
    }
    let email = Regex::new(r"[\w.+-]+@[\w-]+(\.[\w-]+)+").expect("regex");
    out = email.replace_all(&out, mark).into_owned();
    let phone = Regex::new(r"\+?\d[\d\s/().-]{6,}\d").expect("regex");
    out = replace_bounded(&out, &phone, mark);
    let street = Regex::new(r"(?i)\p{L}[\p{L}.-]*(?:straße|strasse|str\.|weg|platz|gasse|allee|ring|damm|ufer|steig|pfad)\s+\d+\s?[a-zA-Z]?").expect("regex");
    out = replace_bounded(&out, &street, mark);
    let plate = Regex::new(r"\p{Lu}{1,3}[ -]\p{Lu}{1,2}[ -]?\d{1,4}[EH]?").expect("regex");
    replace_bounded(&out, &plate, mark)
}

fn names_of(report: &ExportReport) -> Vec<String> {
    let mut names = vec![report.author.clone(), report.incident_commander.clone()];
    names.extend(report.personnel.iter().map(|p| p.name.clone()));
    names.extend(report.parties.iter().map(|p| p.name.clone()));
    names.extend(report.parties.iter().map(|p| p.street.clone()));
    names
}

// ----- content -----

fn paragraph(blocks: &mut Vec<Block>, label: &str, text: &str) {
    if !text.trim().is_empty() {
        blocks.push(Block::BoldParagraph(label.to_string()));
        blocks.push(Block::Paragraph(text.to_string()));
    }
}

fn narrative(blocks: &mut Vec<Block>, report: &ExportReport, t: &Texts<'_>, clean: &dyn Fn(&str) -> String) {
    paragraph(blocks, t.situation, &clean(&report.situation));
    paragraph(blocks, t.actions, &clean(&report.actions));
    paragraph(blocks, t.cause, &clean(&report.cause));
    paragraph(blocks, t.equipment, &clean(&report.equipment));
}

fn fact(label: &str, value: String, none: &str) -> (String, String) {
    (label.to_string(), if value.is_empty() { none.to_string() } else { value })
}

fn incident_facts(incident: &ExportIncident, language: &str, location: String, with_time: bool, t: &Texts<'_>, x: &ExportText) -> Block {
    let when = if with_time { date_time_short(&incident.alarmed_at, language) } else { date(&incident.alarmed_at, language) };
    Block::KeyValue(vec![
        fact(t.dispatch_number, incident.dispatch_number.clone(), t.none),
        fact(t.keyword, join_nonempty(&[incident.alarm_keyword.clone(), incident.keyword_name.clone()], " – "), t.none),
        fact(t.alarm_message, incident.alarm_message.clone(), t.none),
        fact(t.location, location, t.none),
        fact(x.date_only, when, t.none),
    ])
}

fn owner_status(report: &ExportReport, t: &Texts<'_>) -> String {
    join_nonempty(&[report.owner.clone(), (if report.primary { t.primary } else { t.secondary }).to_string()], " · ")
}

fn redacted_content(incident: &ExportIncident, reports: &[ExportReport], language: &str, with_narrative: bool) -> Vec<Block> {
    let t = texts(language);
    let x = export_text(language);
    let mut blocks = vec![
        Block::Title((x.redacted_title)(&incident.dispatch_number)),
        Block::Small(x.redacted_note.to_string()),
        Block::Heading(t.incident.to_string()),
        incident_facts(incident, language, coarse_location(&incident.location), true, &t, &x),
    ];
    for report in reports {
        let names = names_of(report);
        let mark = x.redacted_mark;
        let clean = move |text: &str| clean_text(text, &names, mark);
        blocks.push(Block::Heading(format!("{} · {}", (x.section_report)(&report.number), owner_status(report, &t))));
        blocks.push(Block::KeyValue(vec![
            fact(t.alarmed_at, time(&report.alarmed_at), t.none),
            fact(t.ended_at, report.ended_at.as_deref().map(time).unwrap_or_default(), t.none),
        ]));
        if !report.personnel.is_empty() {
            blocks.push(Block::Heading(format!("{} ({})", x.crew, report.personnel.len())));
            blocks.push(Block::Table {
                headers: x.crew_columns.iter().map(|c| c.to_string()).collect(),
                rows: report
                    .personnel
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        vec![
                            (i + 1).to_string(),
                            p.place.clone(),
                            if p.function.is_empty() && p.guest { t.guest.to_string() } else { p.function.clone() },
                            if p.breathing_apparatus { t.yes.to_string() } else { String::new() },
                        ]
                    })
                    .collect(),
            });
        }
        let ex = extra(language);
        if !report.vehicles.is_empty() {
            blocks.push(Block::Heading(ex.vehicles.to_string()));
            blocks.push(Block::Bullets(report.vehicles.iter().filter(|v| !v.is_empty()).cloned().collect()));
        }
        if !report.parties.is_empty() {
            blocks.push(Block::Heading(x.parties_only.to_string()));
            blocks.push(Block::Bullets(report.parties.iter().map(|p| role_label(&ex, &p.role).to_string()).collect()));
        }
        if report.injured > 0 || report.killed > 0 {
            blocks.push(Block::Paragraph((x.injured_counts)(report.injured, report.killed)));
        }
        blocks.push(Block::Heading(t.narrative.to_string()));
        if with_narrative {
            blocks.push(Block::Small(x.narrative_note.to_string()));
            narrative(&mut blocks, report, &t, &clean);
        } else {
            blocks.push(Block::Paragraph(x.narrative_omitted.to_string()));
        }
        if report.primary {
            blocks.push(Block::Heading(t.statistics.to_string()));
            blocks.push(statistics_block(incident.statistics.as_ref(), &t));
        }
    }
    blocks
}

fn summary_content(incident: &ExportIncident, report: &ExportReport, language: &str) -> Vec<Block> {
    let t = texts(language);
    let x = export_text(language);
    let ex = extra(language);
    let mark = x.redacted_mark;
    let names = names_of(report);
    let mut blocks = vec![
        Block::Title((x.summary_title)(&incident.dispatch_number)),
        Block::Small(owner_status(report, &t)),
        Block::Small(x.summary_note.to_string()),
        Block::Heading(t.incident.to_string()),
        incident_facts(incident, language, full_location(&incident.location), false, &t, &x),
    ];
    if !report.vehicles.is_empty() {
        blocks.push(Block::Heading(ex.vehicles.to_string()));
        blocks.push(Block::Bullets(report.vehicles.iter().filter(|v| !v.is_empty()).cloned().collect()));
    }
    blocks.push(Block::Heading(t.narrative.to_string()));
    blocks.push(Block::Small(x.narrative_note.to_string()));
    narrative(&mut blocks, report, &t, &|text| clean_text(text, &names, mark));
    blocks.push(Block::Heading(t.statistics.to_string()));
    blocks.push(statistics_block(incident.statistics.as_ref(), &t));
    if !report.agencies.is_empty() {
        blocks.push(Block::Heading(ex.agencies.to_string()));
        blocks.push(Block::Table {
            headers: vec![ex.organization.to_string(), ex.forces.to_string(), ex.vehicles.to_string()],
            rows: report
                .agencies
                .iter()
                .map(|a| vec![a.organization.clone(), a.forces.map(|n| n.to_string()).unwrap_or_default(), a.vehicles.map(|n| n.to_string()).unwrap_or_default()])
                .collect(),
        });
    }
    blocks
}

fn insurance_content(incident: &ExportIncident, reports: &[ExportReport], brigade: &str, recipient: &str, language: &str, now: DateTime<Utc>) -> Vec<Block> {
    let t = texts(language);
    let x = export_text(language);
    let ex = extra(language);
    let mut ends: Vec<String> = reports
        .iter()
        .map(|r| r.ended_at.clone().unwrap_or_else(|| r.returned_at.clone()))
        .filter(|e| !e.is_empty())
        .collect();
    ends.sort();
    let mut vehicles: Vec<String> = Vec::new();
    for r in reports {
        for v in &r.vehicles {
            if !v.is_empty() && !vehicles.contains(v) {
                vehicles.push(v.clone());
            }
        }
    }
    let mut owners: Vec<String> = Vec::new();
    for r in reports {
        if !r.owner.is_empty() && !owners.contains(&r.owner) {
            owners.push(r.owner.clone());
        }
    }
    let keyword = join_nonempty(&[incident.alarm_keyword.clone(), incident.keyword_name.clone()], " – ");
    let place = {
        let p = full_location(&incident.location);
        if p.is_empty() { t.none.to_string() } else { p }
    };
    let mut blocks = vec![
        Block::Title(x.insurance_title.to_string()),
        Block::Small((x.issued)(&date(&now.to_rfc3339(), language))),
        Block::Spacer(8.0),
        Block::Paragraph((x.insurance_intro)(
            if brigade.is_empty() { x.brigade_fallback } else { brigade },
            &date(&incident.alarmed_at, language),
            &time(&incident.alarmed_at),
            &keyword,
            &place,
            &incident.dispatch_number,
        )),
    ];
    if let Some(end) = ends.last() {
        blocks.push(Block::Paragraph(if day_of(end) == day_of(&incident.alarmed_at) {
            (x.insurance_end)(&time(end))
        } else {
            (x.insurance_end_other)(&format!("{} {}", date(end, language), time(end)))
        }));
    }
    if !owners.is_empty() {
        blocks.push(Block::Paragraph(format!("{}: {}", ex.department, owners.join(", "))));
    }
    if !vehicles.is_empty() {
        blocks.push(Block::BoldParagraph(x.insurance_vehicles.to_string()));
        blocks.push(Block::Bullets(vehicles));
    }
    if !recipient.is_empty() {
        blocks.push(Block::Spacer(8.0));
        blocks.push(Block::Paragraph(format!("{}: {recipient}", x.insurance_for)));
    }
    blocks.push(Block::Spacer(8.0));
    blocks.push(Block::Small(x.insurance_no_details.to_string()));
    blocks.push(Block::Spacer(50.0));
    blocks.push(Block::Small(x.place_date.to_string()));
    blocks.push(Block::Spacer(20.0));
    blocks.push(Block::Paragraph("______________________________".to_string()));
    blocks.push(Block::Small(x.signer.to_string()));
    blocks
}

fn export_title(variant: &str, dispatch: &str, language: &str) -> String {
    let x = export_text(language);
    match variant {
        "insurance" => format!("{} · {dispatch}", x.insurance_title),
        "summary" => (x.summary_title)(dispatch),
        "redacted" => (x.redacted_title)(dispatch),
        _ => (x.full_title)(dispatch),
    }
}

// ----- lookups -----

struct Lookups {
    persons: HashMap<String, String>,
    vehicles: HashMap<String, String>,
    stations: HashMap<String, String>,
    functions: HashMap<String, Value>,
}

async fn lookups(pool: &sqlx::PgPool) -> ApiResult<Lookups> {
    let persons = sqlx::query("select id::text as id, last_name, first_name from masterdata.person")
        .fetch_all(pool)
        .await?
        .iter()
        .map(|r| (r.get::<String, _>("id"), format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name"))))
        .collect();
    let vehicles = sqlx::query("select id::text as id, designation from masterdata.vehicle")
        .fetch_all(pool)
        .await?
        .iter()
        .map(|r| (r.get::<String, _>("id"), r.get::<String, _>("designation")))
        .collect();
    let stations = sqlx::query("select id::text as id, name from masterdata.station")
        .fetch_all(pool)
        .await?
        .iter()
        .map(|r| (r.get::<String, _>("id"), r.get::<String, _>("name")))
        .collect();
    let functions = sqlx::query("select key, name from masterdata.catalog_entry where kind = 'function'")
        .fetch_all(pool)
        .await?
        .iter()
        .map(|r| (r.get::<String, _>("key"), r.get::<Value, _>("name")))
        .collect();
    Ok(Lookups { persons, vehicles, stations, functions })
}

async fn export_report(auth: &AuthState, user: &AuthedUser, row: &ReportRow, lookups: &Lookups, language: &str, t: &Texts<'_>) -> ApiResult<(ExportReport, Value)> {
    let dto = crate::write::report_response(auth, user, row.id).await?;
    let person = |id: Option<&str>| id.and_then(|i| lookups.persons.get(i).cloned()).unwrap_or_default();
    let owner = if let Some(dept) = &row.department_id {
        sqlx::query_scalar::<_, String>("select name from masterdata.department where id::text = $1")
            .bind(dept)
            .fetch_optional(&auth.db.pool)
            .await?
            .unwrap_or_default()
    } else if let Some(unit) = get_unit(row.unit.as_deref()) {
        if language == "en" { unit.label.1.to_string() } else { unit.label.0.to_string() }
    } else {
        row.unit.clone().unwrap_or_default()
    };
    let detail = sqlx::query("select incident_commander, situation, actions, cause, equipment, returned_at from incidents.report where id = $1")
        .bind(row.id)
        .fetch_one(&auth.db.pool)
        .await?;
    let times = dto.get("times").cloned().unwrap_or(json!({}));
    let personnel: Vec<ExportPerson> = dto
        .get("personnel")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|p| {
            let place = match p.get("standbyStationId").and_then(Value::as_str) {
                Some(st) => format!("{} {}", t.standby, lookups.stations.get(st).cloned().unwrap_or_default()).trim().to_string(),
                None => p.get("vehicleId").and_then(Value::as_str).and_then(|v| lookups.vehicles.get(v).cloned()).unwrap_or_default(),
            };
            let function = p
                .get("function")
                .and_then(Value::as_str)
                .and_then(|k| lookups.functions.get(k))
                .and_then(|n| n.get(language).and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            let pid = p.get("personId").and_then(Value::as_str);
            ExportPerson {
                name: if pid.is_some() { person(pid) } else { s(p, "guestName").to_string() },
                guest: pid.is_none(),
                place,
                function,
                breathing_apparatus: p.get("breathingApparatus").and_then(Value::as_bool).unwrap_or(false),
            }
        })
        .collect();
    let vehicles: Vec<String> = dto
        .get("vehicles")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|v| v.get("vehicleId").and_then(Value::as_str).and_then(|id| lookups.vehicles.get(id).cloned()).unwrap_or_default())
        .collect();
    let parties = dto
        .get("involvedParties")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|p| ExportParty { role: s(p, "role").to_string(), name: s(p, "name").to_string(), street: s(p, "street").to_string() })
        .collect();
    let agencies = dto
        .get("otherAgencies")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|a| ExportAgency {
            organization: s(a, "organization").to_string(),
            forces: a.get("forces").and_then(Value::as_i64),
            vehicles: a.get("vehicles").and_then(Value::as_i64),
        })
        .collect();
    let injuries = dto.get("injuries").cloned().unwrap_or(json!({}));
    let returned: DateTime<Utc> = detail.get("returned_at");
    let report = ExportReport {
        number: row.number.clone(),
        primary: row.primary,
        owner,
        alarmed_at: times.get("alarmedAt").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| row.alarmed_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        ended_at: times.get("endedAt").and_then(Value::as_str).map(str::to_string),
        returned_at: times.get("returnedAt").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| returned.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        incident_commander: detail.get("incident_commander"),
        author: person(row.author_person_id.as_deref()),
        personnel,
        vehicles,
        situation: detail.get("situation"),
        actions: detail.get("actions"),
        cause: detail.get("cause"),
        equipment: detail.get("equipment"),
        parties,
        agencies,
        injured: injuries.get("injured").and_then(Value::as_i64).unwrap_or(0),
        killed: injuries.get("killed").and_then(Value::as_i64).unwrap_or(0),
    };
    Ok((report, dto))
}

/// The content blocks of one report as the PDF shows it; persons whose processing is restricted appear without a name.
fn full_report_blocks(report: &ExportReport, dto: &Value, lookups: &Lookups, restricted: &HashSet<String>, incident: &ExportIncident, language: &str) -> Vec<Block> {
    let t = texts(language);
    let ex = extra(language);
    let name_of = |id: &str| if restricted.contains(id) { ex.restricted.to_string() } else { lookups.persons.get(id).cloned().unwrap_or_else(|| id.to_string()) };
    let times = dto.get("times").cloned().unwrap_or(json!({}));
    let dt = |key: &str| times.get(key).and_then(Value::as_str).map(|v| date_time_short(v, language)).unwrap_or_default();
    let clock = |v: Option<&str>| v.map(time).unwrap_or_default();
    let status = dto.get("status").and_then(Value::as_str).unwrap_or("draft");
    let status_name = t.status.get(status).copied().unwrap_or(status).to_string();
    let mut blocks = vec![
        Block::Title((t.title)(&report.number)),
        Block::Small(format!("{} · {}", owner_status(report, &t), status_name)),
        Block::Heading(t.incident.to_string()),
        Block::KeyValue(vec![
            fact(t.dispatch_number, incident.dispatch_number.clone(), t.none),
            fact(t.keyword, join_nonempty(&[incident.alarm_keyword.clone(), incident.keyword_name.clone()], " – "), t.none),
            fact(t.alarm_message, incident.alarm_message.clone(), t.none),
            fact(t.location, full_location(&incident.location), t.none),
            fact(t.author, report.author.clone(), t.none),
            fact(t.commander, report.incident_commander.clone(), t.none),
        ]),
        Block::Heading(t.times.to_string()),
        Block::KeyValue(vec![
            fact(t.alarmed_at, dt("alarmedAt"), t.none),
            fact(t.departed_at, dt("departedAt"), t.none),
            fact(t.arrived_at, dt("arrivedAt"), t.none),
            fact(t.ended_at, dt("endedAt"), t.none),
            fact(t.returned_at, dt("returnedAt"), t.none),
        ]),
    ];
    let personnel = dto.get("personnel").and_then(Value::as_array).cloned().unwrap_or_default();
    blocks.push(Block::Heading(format!("{} ({})", t.personnel, personnel.len())));
    if personnel.is_empty() {
        blocks.push(Block::Paragraph(t.none.to_string()));
    } else {
        let rows = personnel
            .iter()
            .zip(report.personnel.iter())
            .map(|(p, e)| {
                let name = match p.get("personId").and_then(Value::as_str) {
                    Some(id) => name_of(id),
                    None => format!("{} ({})", s(p, "guestName"), t.guest),
                };
                let hours = p.get("compensation").and_then(|c| c.get("hours")).and_then(Value::as_f64).unwrap_or(0.0);
                let hours = if language == "de" { format!("{hours}").replace('.', ",") } else { format!("{hours}") };
                let breathing = if e.breathing_apparatus {
                    p.get("breathingMinutes").and_then(Value::as_i64).filter(|m| *m > 0).map(|m| format!("{m}′")).unwrap_or_else(|| t.yes.to_string())
                } else {
                    String::new()
                };
                vec![name, e.place.clone(), e.function.clone(), clock(p.get("from").and_then(Value::as_str)), clock(p.get("to").and_then(Value::as_str)), hours, breathing]
            })
            .collect();
        blocks.push(Block::Table {
            headers: vec![t.name, t.place, t.function, t.from, t.to, t.hours, t.breathing].into_iter().map(str::to_string).collect(),
            rows,
        });
    }
    let vehicles = dto.get("vehicles").and_then(Value::as_array).cloned().unwrap_or_default();
    if !vehicles.is_empty() {
        blocks.push(Block::Heading(ex.vehicles.to_string()));
        blocks.push(Block::Table {
            headers: vec![ex.vehicle.to_string(), t.departed_at.to_string(), t.returned_at.to_string(), ex.kilometres.to_string()],
            rows: vehicles
                .iter()
                .map(|v| {
                    vec![
                        v.get("vehicleId").and_then(Value::as_str).and_then(|id| lookups.vehicles.get(id).cloned()).unwrap_or_default(),
                        v.get("departedAt").and_then(Value::as_str).map(|d| date_time_short(d, language)).unwrap_or_default(),
                        v.get("returnedAt").and_then(Value::as_str).map(|d| date_time_short(d, language)).unwrap_or_default(),
                        v.get("kilometres").and_then(Value::as_i64).map(|k| k.to_string()).unwrap_or_default(),
                    ]
                })
                .collect(),
        });
    }
    blocks.push(Block::Heading(t.narrative.to_string()));
    narrative(&mut blocks, report, &t, &|x| x.to_string());
    if report.primary {
        blocks.push(Block::Heading(t.statistics.to_string()));
        blocks.push(statistics_block(incident.statistics.as_ref(), &t));
    }
    let parties = dto.get("involvedParties").and_then(Value::as_array).cloned().unwrap_or_default();
    if !parties.is_empty() {
        blocks.push(Block::Heading(ex.parties.to_string()));
        blocks.push(Block::Table {
            headers: vec![ex.role.to_string(), t.name.to_string(), ex.address.to_string()],
            rows: parties
                .iter()
                .map(|p| {
                    vec![
                        role_label(&ex, s(p, "role")).to_string(),
                        s(p, "name").to_string(),
                        join_nonempty(&[s(p, "street").to_string(), join_nonempty(&[s(p, "postalCode").to_string(), s(p, "city").to_string()], " ")], ", "),
                    ]
                })
                .collect(),
        });
    }
    let agencies = dto.get("otherAgencies").and_then(Value::as_array).cloned().unwrap_or_default();
    if !agencies.is_empty() {
        blocks.push(Block::Heading(ex.agencies.to_string()));
        blocks.push(Block::Table {
            headers: vec![ex.organization.to_string(), ex.forces.to_string(), ex.vehicles.to_string(), String::new()],
            rows: agencies
                .iter()
                .map(|a| {
                    vec![
                        s(a, "organization").to_string(),
                        a.get("forces").and_then(Value::as_i64).map(|n| n.to_string()).unwrap_or_default(),
                        a.get("vehicles").and_then(Value::as_i64).map(|n| n.to_string()).unwrap_or_default(),
                        s(a, "notes").to_string(),
                    ]
                })
                .collect(),
        });
    }
    blocks
}

// ----- the route -----

#[derive(serde::Deserialize)]
pub struct ExportQuery {
    variant: Option<String>,
    lang: Option<String>,
    format: Option<String>,
    recipient: Option<String>,
    note: Option<String>,
    narrative: Option<String>,
}

fn filename(language: &str, dispatch: &str, variant: &str, extension: &str) -> String {
    let raw = format!("{}_{dispatch}_{variant}", if language == "de" { "Einsatz" } else { "Incident" });
    let mut out = String::new();
    let mut pending = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
            out.push(c);
            pending = false;
        } else if !pending {
            out.push('_');
            pending = true;
        }
    }
    format!("{out}.{extension}")
}

pub async fn export_incident(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ExportQuery>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    // Nest `ReportExportQuery`.
    let variant = match query.variant.as_deref() {
        Some(v @ ("full" | "redacted" | "insurance" | "summary")) => v.to_string(),
        _ => return Err(invalid("variant", "Invalid option: expected one of \"full\"|\"redacted\"|\"insurance\"|\"summary\"")),
    };
    if query.lang.as_deref().is_some_and(|l| l != "de" && l != "en") {
        return Err(invalid("lang", "Invalid option: expected one of \"de\"|\"en\""));
    }
    let format = match query.format.as_deref() {
        None | Some("pdf") => "pdf",
        Some("json") => "json",
        _ => return Err(invalid("format", "Invalid option: expected one of \"pdf\"|\"json\"")),
    };
    let recipient = query.recipient.clone().unwrap_or_default().trim().to_string();
    let note = query.note.clone().unwrap_or_default().trim().to_string();
    if recipient.chars().count() > 200 {
        return Err(invalid("recipient", "Too big: expected string to have <=200 characters"));
    }
    if note.chars().count() > 200 {
        return Err(invalid("note", "Too big: expected string to have <=200 characters"));
    }
    let narrative_flag = match query.narrative.as_deref() {
        None => false,
        Some("true") => true,
        Some("false") => false,
        _ => return Err(invalid("narrative", "Invalid option: expected one of \"true\"|\"false\"")),
    };
    let incident_id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let incident_row = sqlx::query("select dispatch_number, alarm_keyword, alarm_message, alarmed_at, location, statistics from incidents.incident where id = $1")
        .bind(incident_id)
        .fetch_optional(&auth.db.pool)
        .await?
        .ok_or_else(ForgaError::not_found)?;
    let sql = format!("select {} from incidents.report where incident_id = $1 order by alarmed_at, number", access::REPORT_COLS);
    let all: Vec<ReportRow> = sqlx::query(&sql).bind(incident_id).fetch_all(&auth.db.pool).await?.iter().map(ReportRow::from_row).collect();
    if !access::incident_visible(&user, &all) {
        return Err(ForgaError::not_found());
    }
    let readable: Vec<&ReportRow> = all.iter().filter(|r| r.can_read(&user)).collect();
    if readable.is_empty() {
        return Err(ForgaError::not_found());
    }
    let language = match query.lang.as_deref() {
        Some("en") => "en",
        Some("de") => "de",
        _ if user.language == "en" => "en",
        _ => "de",
    };
    let dispatch: String = incident_row.get("dispatch_number");
    let keyword: String = incident_row.get("alarm_keyword");
    let keyword_name = sqlx::query_scalar::<_, Value>("select name from incidents.alarm_keyword where key = $1")
        .bind(&keyword)
        .fetch_optional(&auth.db.pool)
        .await?
        .and_then(|n| n.get(language).and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    let alarmed: DateTime<Utc> = incident_row.get("alarmed_at");
    let incident = ExportIncident {
        dispatch_number: dispatch.clone(),
        alarm_keyword: keyword,
        keyword_name,
        alarm_message: incident_row.get("alarm_message"),
        alarmed_at: alarmed.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        location: incident_row.get("location"),
        statistics: incident_row.get::<Option<Value>, _>("statistics"),
    };
    let brigade_setting = sqlx::query_scalar::<_, Value>("select value from core.setting where section = 'brigade'")
        .fetch_optional(&auth.db.pool)
        .await?
        .unwrap_or(json!({}));
    let brigade_name = brigade_setting.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let t = texts(language);
    let x = export_text(language);
    let lookups = lookups(&auth.db.pool).await?;

    let mut exported: Vec<(ExportReport, Value)> = Vec::new();
    // Everything the reports hold: only for readers who may see all parts of all of them (injuries are health data).
    if variant == "full" && readable.iter().any(|r| !access::can_see_injuries(&user, r)) {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "incidents.exportFullRestricted"));
    }
    for row in &readable {
        exported.push(export_report(&auth, &user, row, &lookups, language, &t).await?);
    }

    let mut person_ids: Vec<String> = Vec::new();
    let (file_name, content_type, body): (String, &'static str, Vec<u8>) = if variant == "full" {
        let mut ids: Vec<String> = Vec::new();
        for (_, dto) in &exported {
            for p in dto.get("personnel").and_then(Value::as_array).into_iter().flatten() {
                if let Some(pid) = p.get("personId").and_then(Value::as_str) {
                    if !ids.contains(&pid.to_string()) {
                        ids.push(pid.to_string());
                    }
                }
            }
        }
        let restricted = forga_core::privacy::restricted_ids(&auth.db.pool, Some(&ids)).await?;
        person_ids = ids.iter().filter(|i| !restricted.contains(*i)).cloned().collect();
        if format == "json" {
            let reports: Vec<Value> = exported
                .iter()
                .map(|(_, dto)| {
                    let mut report = dto.clone();
                    let personnel = report.get("personnel").and_then(Value::as_array).cloned().unwrap_or_default();
                    let is_restricted = |p: &Value| p.get("personId").and_then(Value::as_str).is_some_and(|id| restricted.contains(id));
                    let kept: Vec<Value> = personnel.iter().filter(|p| !is_restricted(p)).cloned().collect();
                    report["restrictedPersonnel"] = json!(personnel.iter().filter(|p| is_restricted(p)).count());
                    report["personnel"] = Value::Array(kept);
                    report
                })
                .collect();
            let doc = json!({
                "exportedAt": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "incident": {
                    "dispatchNumber": incident.dispatch_number,
                    "alarmKeyword": incident.alarm_keyword,
                    "alarmMessage": incident.alarm_message,
                    "alarmedAt": incident.alarmed_at,
                    "location": incident.location,
                    "statistics": incident.statistics,
                },
                "reports": reports,
            });
            (
                filename(language, &dispatch, &variant, "json"),
                "application/json; charset=utf-8",
                serde_json::to_vec_pretty(&doc).unwrap_or_default(),
            )
        } else {
            let mut blocks = vec![
                Block::Title((x.full_title)(&dispatch)),
                Block::Small((x.full_note)(exported.len())),
                Block::Heading(t.incident.to_string()),
                incident_facts(&incident, language, full_location(&incident.location), true, &t, &x),
            ];
            for (index, (report, dto)) in exported.iter().enumerate() {
                if index > 0 {
                    blocks.push(Block::Spacer(40.0));
                }
                blocks.extend(full_report_blocks(report, dto, &lookups, &restricted, &incident, language));
            }
            let pdf = documents::render_letter_pdf(&LetterOptions {
                title: export_title("full", &dispatch, language),
                brigade: brigade_name.clone(),
                language: language.to_string(),
                date_label: Utc::now().with_timezone(&Berlin).format("%d.%m.%Y").to_string(),
                blocks,
                attachments: vec![],
            });
            (filename(language, &dispatch, &variant, "pdf"), PDF_CONTENT_TYPE, pdf)
        }
    } else {
        let reports: Vec<&ExportReport> = exported.iter().map(|(r, _)| r).collect();
        let main = reports.iter().find(|r| r.primary).or_else(|| reports.first()).copied().expect("at least one report");
        let blocks = match variant.as_str() {
            "redacted" => redacted_content(&incident, &exported.iter().map(|(r, _)| clone_report(r)).collect::<Vec<_>>(), language, narrative_flag),
            "summary" => summary_content(&incident, main, language),
            _ => insurance_content(&incident, &exported.iter().map(|(r, _)| clone_report(r)).collect::<Vec<_>>(), &brigade_name, &recipient, language, Utc::now()),
        };
        let pdf = documents::render_letter_pdf(&LetterOptions {
            title: export_title(&variant, &dispatch, language),
            brigade: brigade_name.clone(),
            language: language.to_string(),
            date_label: Utc::now().with_timezone(&Berlin).format("%d.%m.%Y").to_string(),
            blocks,
            attachments: vec![],
        });
        (filename(language, &dispatch, &variant, "pdf"), PDF_CONTENT_TYPE, pdf)
    };

    let mut details = json!({
        "incidentId": incident_id.to_string(),
        "dispatchNumber": dispatch,
        "variant": variant,
        "format": format,
        "reportIds": readable.iter().map(|r| r.id.to_string()).collect::<Vec<_>>(),
    });
    if !note.is_empty() {
        details["note"] = json!(note);
    }
    if variant == "insurance" && !recipient.is_empty() {
        details["recipient"] = json!(recipient);
    }
    if !person_ids.is_empty() {
        details["personIds"] = json!(person_ids);
    }
    auth.audit("incidents.exported", details, Some(user.id), user.impersonator.as_ref().map(|i| i.id)).await?;
    if variant == "full" && !person_ids.is_empty() {
        let refs: Vec<Option<&str>> = person_ids.iter().map(|p| Some(p.as_str())).collect();
        forga_core::access_log::record(&auth.db.pool, &user, &refs, EXPORT_ACCESS_AREA).await;
    }
    Ok(documents::file_response(body, content_type, &file_name, false))
}

fn clone_report(r: &ExportReport) -> ExportReport {
    ExportReport {
        number: r.number.clone(),
        primary: r.primary,
        owner: r.owner.clone(),
        alarmed_at: r.alarmed_at.clone(),
        ended_at: r.ended_at.clone(),
        returned_at: r.returned_at.clone(),
        incident_commander: r.incident_commander.clone(),
        author: r.author.clone(),
        personnel: r
            .personnel
            .iter()
            .map(|p| ExportPerson { name: p.name.clone(), guest: p.guest, place: p.place.clone(), function: p.function.clone(), breathing_apparatus: p.breathing_apparatus })
            .collect(),
        vehicles: r.vehicles.clone(),
        situation: r.situation.clone(),
        actions: r.actions.clone(),
        cause: r.cause.clone(),
        equipment: r.equipment.clone(),
        parties: r.parties.iter().map(|p| ExportParty { role: p.role.clone(), name: p.name.clone(), street: p.street.clone() }).collect(),
        agencies: r.agencies.iter().map(|a| ExportAgency { organization: a.organization.clone(), forces: a.forces, vehicles: a.vehicles }).collect(),
        injured: r.injured,
        killed: r.killed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_names_mail_phone_street_and_plate() {
        let text = "Max Muster rief an (0171 1234567), mail info@example.org, Hauptstraße 12, Kennzeichen S-AB 123.";
        let out = clean_text(text, &["Muster, Max".to_string()], "[x]");
        assert!(!out.contains("Muster") && !out.contains("0171") && !out.contains("@") && !out.contains("Hauptstraße") && !out.contains("S-AB"));
        assert!(out.contains("[x]"));
    }

    #[test]
    fn keeps_words_that_only_contain_a_name() {
        assert_eq!(clean_text("Musterstadt brannte", &["Muster".to_string()], "[x]"), "Musterstadt brannte");
    }

    fn location() -> Value {
        json!({ "street": "Hauptstraße", "houseNumber": "12", "postalCode": "89073", "city": "Musterstadt", "district": "Mitte", "object": "Lagerhalle Weber", "addition": "" })
    }

    fn incident() -> ExportIncident {
        ExportIncident {
            dispatch_number: "2026-4711".into(),
            alarm_keyword: "B3".into(),
            keyword_name: "Gebäudebrand".into(),
            alarm_message: "Rauch aus Dach".into(),
            alarmed_at: "2026-03-10T13:07:00Z".into(),
            location: location(),
            statistics: Some(json!({ "mainType": "fire", "ownMunicipality": true, "fireSize": "medium" })),
        }
    }

    fn report() -> ExportReport {
        ExportReport {
            number: "2026-017".into(),
            primary: true,
            owner: "Abteilung Mitte".into(),
            alarmed_at: "2026-03-10T13:07:00Z".into(),
            ended_at: Some("2026-03-10T15:41:00Z".into()),
            returned_at: "2026-03-10T16:05:00Z".into(),
            incident_commander: "Karl Kommandeur".into(),
            author: "Anna Autorin".into(),
            personnel: vec![
                ExportPerson { name: "Keller, Jonas".into(), guest: false, place: "LF 16/12".into(), function: "Maschinist".into(), breathing_apparatus: true },
                ExportPerson { name: "Max Gast".into(), guest: true, place: "LF 16/12".into(), function: String::new(), breathing_apparatus: false },
            ],
            vehicles: vec!["LF 16/12".into()],
            situation: "Eigentümer Erika Mustermann (Hauptstraße 12, Tel. 0731 123456, erika@example.org) meldet Rauch. Jonas Keller geht unter Atemschutz vor, Kennzeichen MU-XY 12 steht davor.".into(),
            actions: "Brandbekämpfung durch Keller. Karl Kommandeur leitet.".into(),
            cause: "Defekt".into(),
            equipment: String::new(),
            parties: vec![ExportParty { role: "owner".into(), name: "Erika Mustermann".into(), street: "Hauptstraße 12".into() }],
            agencies: vec![ExportAgency { organization: "Polizei".into(), forces: Some(2), vehicles: Some(1) }],
            injured: 1,
            killed: 0,
        }
    }

    /// All text of the blocks (Nest `textOf`).
    fn text_of(blocks: &[Block]) -> String {
        let mut out: Vec<String> = Vec::new();
        for block in blocks {
            match block {
                Block::Title(t) | Block::Heading(t) | Block::Paragraph(t) | Block::BoldParagraph(t) | Block::Small(t) | Block::Warning(t) | Block::Right(t) => out.push(t.clone()),
                Block::Lines(l) | Block::Bullets(l) => out.extend(l.iter().cloned()),
                Block::KeyValue(rows) => {
                    for (k, v) in rows {
                        out.push(k.clone());
                        out.push(v.clone());
                    }
                }
                Block::Table { headers, rows } => {
                    out.extend(headers.iter().cloned());
                    for row in rows {
                        out.extend(row.iter().cloned());
                    }
                }
                Block::Spacer(_) => {}
            }
        }
        out.join("\n")
    }

    fn assert_absent(content: &str, forbidden: &[&str]) {
        for word in forbidden {
            assert!(!content.contains(word), "unexpected {word:?} in:\n{content}");
        }
    }

    fn assert_present(content: &str, expected: &[&str]) {
        for word in expected {
            assert!(content.contains(word), "missing {word:?} in:\n{content}");
        }
    }

    #[test]
    fn blacks_out_names_mail_phone_address_and_plate_of_a_report() {
        let r = report();
        let out = clean_text(&r.situation, &["Keller, Jonas".to_string(), "Erika Mustermann".to_string()], "[x]");
        assert_absent(&out, &["Erika", "Mustermann", "Jonas", "Keller", "erika@example.org", "0731 123456", "Hauptstraße 12", "MU-XY 12"]);
        assert!(out.contains("[x]"));
        assert!(out.contains("Rauch"));
    }

    #[test]
    fn keeps_words_that_only_contain_a_name_next_to_a_match() {
        assert_eq!(clean_text("Kellerbrand im Keller", &["Keller".to_string()], "[x]"), "Kellerbrand im [x]");
    }

    #[test]
    fn redacted_export_has_no_names_personal_times_or_addresses() {
        let content = text_of(&redacted_content(&incident(), &[report()], "de", false));
        assert_absent(&content, &["Keller", "Jonas", "Max Gast", "Kommandeur", "Autorin", "Mustermann", "Hauptstraße 12", "Lagerhalle", "13:12", "13:20", "14:12", "14:20"]);
    }

    #[test]
    fn redacted_export_shows_crew_as_numbers_party_roles_and_coarse_location() {
        let content = text_of(&redacted_content(&incident(), &[report()], "de", false));
        assert_present(&content, &["Maschinist", "Eigentümer/in", "Hauptstraße, Mitte"]);
        assert_eq!(coarse_location(&location()), "Hauptstraße, Mitte");
    }

    #[test]
    fn redacted_export_leaves_out_free_texts_unless_asked_for_then_cleaned() {
        let content = text_of(&redacted_content(&incident(), &[report()], "de", false));
        assert_absent(&content, &["Rauch gemeldet"]);
        assert_present(&content, &["nicht enthalten"]);
        let with_narrative = text_of(&redacted_content(&incident(), &[report()], "de", true));
        assert_present(&with_narrative, &["Brandbekämpfung durch [geschwärzt]"]);
        assert_absent(&with_narrative, &["Keller", "Mustermann", "erika@example.org", "0731", "MU-XY"]);
    }

    #[test]
    fn summary_has_incident_features_but_no_personnel_times_or_persons() {
        let content = text_of(&summary_content(&incident(), &report(), "de"));
        assert_present(&content, &["2026-4711", "Gebäudebrand", "Rauch aus Dach", "LF 16/12", "Defekt", "Polizei", "Brandbekämpfung durch"]);
        assert_absent(&content, &["Jonas", "Keller", "Max Gast", "Maschinist", "Kommandeur", "Autorin", "Erika", "Mustermann", "erika@example.org", "0731", "MU-XY", "13:12", "13:20", "15:41"]);
        let clock = Regex::new(r"\d{1,2}:\d{2}").unwrap();
        assert!(!clock.is_match(&content), "clock time in:\n{content}");
    }

    #[test]
    fn insurance_confirms_date_place_keyword_number_and_vehicles() {
        let now = DateTime::parse_from_rfc3339("2026-03-12T08:00:00Z").unwrap().with_timezone(&Utc);
        let content = text_of(&insurance_content(&incident(), &[report()], "Freiwillige Feuerwehr Musterstadt", "Muster Versicherung AG", "de", now));
        assert_present(&content, &["Freiwillige Feuerwehr Musterstadt", "Hauptstraße 12", "B3 – Gebäudebrand", "2026-4711", "LF 16/12", "Muster Versicherung AG", "Kommandant/in"]);
    }

    #[test]
    fn insurance_names_no_person_and_tells_nothing_of_the_course() {
        let now = DateTime::parse_from_rfc3339("2026-03-12T08:00:00Z").unwrap().with_timezone(&Utc);
        let content = text_of(&insurance_content(&incident(), &[report()], "Freiwillige Feuerwehr Musterstadt", "Muster Versicherung AG", "de", now));
        assert_absent(&content, &["Keller", "Jonas", "Gast", "Kommandeur", "Autorin", "Mustermann", "Rauch gemeldet", "Brandbekämpfung", "Defekt"]);
    }

    #[test]
    fn insurance_without_recipient_has_no_issued_for_line() {
        let content = text_of(&insurance_content(&incident(), &[report()], "FFW", "", "de", Utc::now()));
        assert!(!content.contains("ausgestellt für"));
    }

    #[test]
    fn coarse_location_drops_house_number() {
        let l = json!({ "street": "Hauptstraße", "houseNumber": "12", "city": "Musterstadt", "district": "" });
        assert_eq!(coarse_location(&l), "Hauptstraße, Musterstadt");
    }
}
