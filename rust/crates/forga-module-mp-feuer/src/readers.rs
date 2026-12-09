//! Dataset readers for MP-Feuer transfer archives (Nest `readers/*`).

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use chrono_tz::Europe::Berlin;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::archive::{
    group_rows, transfer_flag, transfer_person_list, transfer_person_name, transfer_persons, TransferArchive, TransferPerson,
};

fn cell(row: &HashMap<String, String>, column: &str) -> String {
    row.get(column).map(|s| s.trim().to_string()).unwrap_or_default()
}

fn row_json(archive: &str, values: Map<String, Value>) -> Value {
    json!({ "archive": archive, "values": Value::Object(values) })
}

fn values_map(entries: &[(&str, String)]) -> Map<String, Value> {
    entries.iter().map(|(k, v)| ((*k).to_string(), json!(v))).collect()
}

fn person_rank(p: &TransferPerson) -> i32 {
    (if p.left { 2 } else { 0 }) + (if p.youth { 1 } else { 0 })
}

/// Entry and exit date of a person row of an archive (`YYYY-MM-DD` or empty).
fn membership_dates(person: &TransferPerson) -> (String, String) {
    let prefix = if person.youth { "JUG" } else { "PER" };
    let v = |column: &str| person.row.get(&format!("{prefix}_{column}")).cloned().unwrap_or_default();
    let day = |raw: String| raw.chars().take(10).collect::<String>();
    let left_on = if person.left {
        let raw = v("AKTIV_BD");
        day(if raw.is_empty() { v("ARCHIV_DAT") } else { raw })
    } else {
        String::new()
    };
    (day(v("AKTIV_VD")), left_on)
}

/// One main row per person (the appearance in the archive that is current, not youth, preferred) and one row per
/// further appearance in another archive or table with `additionalMembership`: its department with the entry and exit
/// date the archive gives. A youth membership that is still open ends with the start of a later non-youth one.
pub fn read_persons(archives: &[TransferArchive]) -> Vec<Value> {
    let labels: HashMap<&str, &str> = archives.iter().map(|a| (a.key.as_str(), a.label.as_str())).collect();
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<TransferPerson>> = HashMap::new();
    for (_, person) in transfer_person_list(archives) {
        let key = format!("{}|{}|{}", person.last_name, person.first_name, person.birth_date).to_lowercase();
        if !groups.contains_key(&key) {
            order.push(key.clone());
        }
        groups.entry(key).or_default().push(person);
    }
    let mut rows = Vec::new();
    for key in order {
        let appearances = groups.remove(&key).unwrap_or_default();
        // The first of the lowest rank is the main row.
        let main = (0..appearances.len()).min_by_key(|&i| (person_rank(&appearances[i]), i)).unwrap_or(0);
        let person = &appearances[main];
        let prefix = if person.youth { "JUG" } else { "PER" };
        let v = |column: &str| person.row.get(&format!("{prefix}_{column}")).cloned().unwrap_or_default();
        let (joined_on, left_on) = membership_dates(person);
        let mobile = {
            let m = v("MOB_PRIV");
            if m.is_empty() { v("MOB_GES") } else { m }
        };
        let email = {
            let e = v("MAIL_PRIV");
            if e.is_empty() { v("MAIL_GES") } else { e }
        };
        rows.push(row_json(
            &person.archive,
            values_map(&[
                ("salutation", v("ANREDE")),
                ("firstName", person.first_name.clone()),
                ("lastName", person.last_name.clone()),
                ("street", v("STRASSE")),
                ("postalCode", v("PLZ")),
                ("city", v("ORT")),
                ("phonePrivate", v("TEL_PRIV")),
                ("phoneMobile", mobile),
                ("phoneWork", v("TEL_GES")),
                ("email", email),
                ("birthDate", person.birth_date.clone()),
                ("gender", v("GESCHLECHT_OW")),
                ("joinedOn", joined_on),
                ("leftOn", left_on),
                ("exitReason", if person.left { v("AKTIV_GRUND") } else { String::new() }),
                ("status", if person.youth && !person.left { "jugend".into() } else { String::new() }),
                ("department", labels.get(person.archive.as_str()).unwrap_or(&"").to_string()),
            ]),
        ));

        let dates: Vec<(String, String)> = appearances.iter().map(membership_dates).collect();
        for (i, other) in appearances.iter().enumerate() {
            if i == main {
                continue;
            }
            let (joined_on, mut left_on) = dates[i].clone();
            if left_on.is_empty() && other.youth && !joined_on.is_empty() {
                // Open youth membership: it ends where a later operational one starts.
                left_on = (0..appearances.len())
                    .filter(|&j| !appearances[j].youth && !dates[j].0.is_empty() && dates[j].0 > joined_on)
                    .map(|j| dates[j].0.clone())
                    .min()
                    .unwrap_or_default();
            }
            rows.push(row_json(
                &other.archive,
                values_map(&[
                    ("firstName", other.first_name.clone()),
                    ("lastName", other.last_name.clone()),
                    ("birthDate", other.birth_date.clone()),
                    ("joinedOn", joined_on),
                    ("leftOn", left_on),
                    ("department", labels.get(other.archive.as_str()).unwrap_or(&"").to_string()),
                    ("additionalMembership", "ja".into()),
                ]),
            ));
        }
    }
    rows
}

fn is_evd(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case("evd")
}

fn brigade_wide(name: &str) -> bool {
    let text = name.to_lowercase();
    if text.contains("abteilung") || text.contains("(abt") {
        return false;
    }
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^(kommandant|stellv|stv\.?\s|[12]\. stellv)").unwrap());
    re.is_match(&text) || text.contains("gesamt") || text.contains("führungsgruppe") || text.contains("fuehrungsgruppe")
}

pub fn read_career(archives: &[TransferArchive]) -> Vec<Value> {
    let persons = transfer_persons(archives);
    let mut rows = Vec::new();
    let mut push = |archive: &TransferArchive, person_id: &str, kind: &str, name: &str, date: &str, valid_until: &str, brigade_office: bool| {
        let Some(person) = persons.get(person_id) else { return };
        let name = name.trim();
        if name.is_empty() || date.is_empty() {
            return;
        }
        rows.push(row_json(
            &archive.key,
            values_map(&[
                ("personName", transfer_person_name(person)),
                ("birthDate", person.birth_date.clone()),
                ("kind", kind.to_string()),
                ("name", name.to_string()),
                ("date", date.chars().take(10).collect()),
                ("validUntil", valid_until.chars().take(10).collect()),
                ("department", archive.label.clone()),
                ("brigadeOffice", if brigade_office { "ja".into() } else { String::new() }),
            ]),
        ));
    };
    for archive in archives {
        if archive.has("PER_LEHRG") {
            for c in archive.query("select * from PER_LEHRG") {
                if transfer_flag(c.get("PER_LEHRG_OK").map(String::as_str)).is_empty() {
                    continue;
                }
                let name = {
                    let long = cell(&c, "PER_LEHRG_LANG");
                    if long.is_empty() { cell(&c, "PER_LEHRG_KURZ") } else { long }
                };
                let date = {
                    let a = cell(&c, "PER_ZEITRAUM_BD");
                    if !a.is_empty() {
                        a
                    } else {
                        let b = cell(&c, "PER_ZEITRAUM_VD");
                        if !b.is_empty() { b } else { cell(&c, "PER_BESTAETIG_DAT") }
                    }
                };
                push(archive, &cell(&c, "PER_INDEX"), "Lehrgang", &name, &date, &cell(&c, "PER_GUELTIG_BD"), false);
            }
        }
        if archive.has("PER_HIST") {
            for h in archive.query("select * from PER_HIST where PER_HIST_KATEGORIE_OW in ('Dienstgrad', 'Ehrung', 'Funktion')") {
                let name = {
                    let long = cell(&h, "PER_HIST_LANG");
                    if long.is_empty() { cell(&h, "PER_HIST_KURZ") } else { long }
                };
                let office = cell(&h, "PER_HIST_KATEGORIE_OW") == "Funktion";
                let evd = office && is_evd(&name);
                let kind = if evd {
                    "Lehrgang".to_string()
                } else if office {
                    "Amt".to_string()
                } else {
                    cell(&h, "PER_HIST_KATEGORIE_OW")
                };
                let valid = if office && !evd { cell(&h, "PER_ZEITRAUM_BD") } else { String::new() };
                push(
                    archive,
                    &cell(&h, "PER_INDEX"),
                    &kind,
                    &name,
                    &cell(&h, "PER_ZEITRAUM_VD"),
                    &valid,
                    office && !evd && brigade_wide(&name),
                );
            }
        }
    }
    rows
}

fn read_checks(archives: &[TransferArchive], pattern: &Regex, extra: impl Fn(&HashMap<String, String>) -> Vec<(&str, String)>) -> Vec<Value> {
    let persons = transfer_persons(archives);
    let mut rows = Vec::new();
    for archive in archives {
        if !archive.has("PER_PRUEF") {
            continue;
        }
        for check in archive.query("select * from PER_PRUEF where PER_PRUEF_DAT <> '' order by PER_PRUEF_DAT") {
            let Some(person) = persons.get(&cell(&check, "PER_INDEX")) else { continue };
            if person.left {
                continue;
            }
            let label = format!("{} {}", cell(&check, "PER_PRUEF_KURZ"), cell(&check, "PER_PRUEF_LANG"));
            if !pattern.is_match(&label) {
                continue;
            }
            let mut vals = values_map(&[
                ("personName", transfer_person_name(person)),
                ("date", cell(&check, "PER_PRUEF_DAT").chars().take(10).collect()),
            ]);
            for (k, v) in extra(&check) {
                vals.insert(k.to_string(), json!(v));
            }
            rows.push(row_json(&archive.key, vals));
        }
    }
    rows
}

pub fn read_examinations(archives: &[TransferArchive]) -> Vec<Value> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)\bG\s*-?\s*26").unwrap());
    read_checks(archives, re, |c| {
        vec![
            ("validUntil", cell(c, "PER_GUELTIG_BD").chars().take(10).collect()),
            ("examiner", cell(c, "PER_PRUEF_ORT")),
        ]
    })
}

pub fn read_stress_exercises(archives: &[TransferArchive]) -> Vec<Value> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)AS-Strecke|Belastungs(ü|ue)bung").unwrap());
    read_checks(archives, re, |c| {
        let label = format!("{} {}", cell(c, "PER_PRUEF_KURZ"), cell(c, "PER_PRUEF_LANG"));
        vec![
            (
                "kind",
                if label.to_lowercase().contains("strecke") {
                    "Atemschutzstrecke".into()
                } else {
                    "Belastungsübung".into()
                },
            ),
            ("passed", if cell(c, "PER_PRUEF_OK") == "0" { "nein".into() } else { "ja".into() }),
            ("facility", cell(c, "PER_PRUEF_ORT")),
        ]
    })
}

pub fn read_sessions(archives: &[TransferArchive]) -> Vec<Value> {
    let persons = transfer_persons(archives);
    let excused = ["UPE_PER_MERKMAL_EN", "UPE_PER_MERKMAL_KR", "UPE_PER_MERKMAL_UR"];
    let mut rows = Vec::new();
    for archive in archives {
        if !archive.has("UPE_STAMM") || !archive.has("UPE_PERS") {
            continue;
        }
        let participants = group_rows(archive.query("select * from UPE_PERS"), "UPE_INDEX");
        for s in archive.query("select * from UPE_STAMM where UPE_ZEIT_V <> '' order by UPE_ZEIT_V") {
            let topic = cell(&s, "UPE_THEMA")
                .split(['\r', '\n'])
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("")
                .to_string();
            let art = cell(&s, "UPE_ART");
            let title = {
                let t = if topic.is_empty() { art.clone() } else { topic };
                let t = if t.is_empty() { "Dienst".into() } else { t };
                t.chars().take(200).collect::<String>()
            };
            let zeit_v = cell(&s, "UPE_ZEIT_V");
            let zeit_b = cell(&s, "UPE_ZEIT_B");
            let session = values_map(&[
                ("department", archive.label.clone()),
                ("date", zeit_v.chars().take(10).collect()),
                ("start", zeit_v.chars().skip(11).take(5).collect()),
                ("end", zeit_b.chars().skip(11).take(5).collect()),
                ("type", art),
                ("title", title),
            ]);
            rows.push(row_json(&archive.key, session.clone()));
            for p in participants.get(&cell(&s, "UPE_ID")).into_iter().flatten() {
                let person = persons.get(&cell(p, "UPE_PER_INDEX"));
                let mut vals = session.clone();
                vals.insert(
                    "personName".into(),
                    json!(person.map(transfer_person_name).unwrap_or_else(|| cell(p, "UPE_PER_NAME"))),
                );
                vals.insert(
                    "attendance".into(),
                    json!(if excused.iter().any(|f| p.get(*f).map(String::as_str) == Some("1")) {
                        "entschuldigt"
                    } else {
                        "anwesend"
                    }),
                );
                vals.insert("breathingApparatus".into(), json!(transfer_flag(p.get("UPE_PER_MERKMAL_AS").map(String::as_str))));
                rows.push(row_json(&archive.key, vals));
            }
        }
    }
    rows
}

const EQUIP_FAMILIES: &[(&str, &str)] = &[
    ("GAS", "Atemschutz"),
    ("GEL", "Elektro"),
    ("GFU", "Funk"),
    ("GHR", "Rettungsgeräte"),
    ("GMP", "Rettungsgeräte"),
    ("GSL", "Schläuche und Armaturen"),
    ("GSO", "Rettungsgeräte"),
];

fn group_category(group: &str) -> Option<&'static str> {
    match group {
        "Leiter" | "Leitern" => Some("Leitern"),
        "Beleuchtung" | "Beleuchtung Batterie Ex" | "ortsveränderliche el. Betriebsmittel" | "ortsfeste el. Betriebsmittel" => Some("Elektro"),
        "Sanitätsgerät" => Some("Rettungsgeräte"),
        "Schutzkleidung" | "Schutzkleidungen" => Some("Schutzausrüstung"),
        _ => None,
    }
}

fn retired_equip(item: &HashMap<String, String>, prefix: &str) -> bool {
    let status = cell(item, &format!("{prefix}_STATUS")).to_lowercase();
    status == "außer betrieb" || status == "ausser betrieb" || !cell(item, &format!("{prefix}_ARCHIV_DAT")).is_empty()
}

fn inventory_number_equip(prefix: &str, item: &HashMap<String, String>) -> String {
    let inventory = cell(item, &format!("{prefix}_INVENTAR_NR"));
    if !inventory.is_empty() {
        return inventory;
    }
    let barcode = cell(item, &format!("{prefix}_BARCODE_NR"));
    if !barcode.is_empty() {
        return barcode;
    }
    let number = cell(item, &format!("{prefix}_NR"));
    let id = cell(item, &format!("{prefix}_ID")).replace('-', "");
    let id: String = id.chars().take(8).collect::<String>().to_lowercase();
    if number.is_empty() {
        format!("{prefix}-{id}")
    } else {
        format!("{prefix}-{number}-{id}")
    }
}

fn today_berlin() -> String {
    Utc::now().with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

/// A check row whose short or long designation starts with "Haltbar" (Haltbarkeit) records a shelf life.
fn is_shelf_life_check(row: &HashMap<String, String>, prefix: &str) -> bool {
    ["PRUEF_KURZ", "PRUEF_LANG"]
        .iter()
        .any(|suffix| cell(row, &format!("{prefix}_{suffix}")).trim().to_lowercase().starts_with("haltbar"))
}

pub fn read_equipment(archives: &[TransferArchive]) -> Vec<Value> {
    let mut models: HashMap<String, HashSet<String>> = HashMap::new();
    for archive in archives {
        for (prefix, _) in EQUIP_FAMILIES {
            if !archive.has(&format!("{prefix}_STAMM")) {
                continue;
            }
            for item in archive.query(&format!("select * from {prefix}_STAMM")) {
                if retired_equip(&item, prefix) {
                    continue;
                }
                let name = cell(&item, &format!("{prefix}_BEZEICHNUNG"));
                let model = cell(&item, &format!("{prefix}_TYP"));
                if name.is_empty() || model.is_empty() {
                    continue;
                }
                models.entry(name).or_default().insert(model);
            }
        }
    }
    let mut rows = Vec::new();
    for archive in archives {
        for (prefix, category) in EQUIP_FAMILIES {
            let table = format!("{prefix}_STAMM");
            if !archive.has(&table) {
                continue;
            }
            let checks = if archive.has(&format!("{prefix}_PRUEF")) {
                group_rows(archive.query(&format!("select * from {prefix}_PRUEF")), &format!("{prefix}_INDEX"))
            } else {
                HashMap::new()
            };
            for item in archive.query(&format!("select * from {table}")) {
                if retired_equip(&item, prefix) {
                    continue;
                }
                let name = cell(&item, &format!("{prefix}_BEZEICHNUNG"));
                if name.is_empty() {
                    continue;
                }
                let group = {
                    let g = cell(&item, &format!("{prefix}_GRUPPE"));
                    if g.is_empty() { cell(&item, &format!("{prefix}_KATEGORIE_OW")) } else { g }
                };
                // "Haltbarkeit" rows are shelf-life dates (escape hoods, combination filters), not inspections: the
                // latest of them (also in the future) becomes the expiry date of the item.
                let mut expires_on = String::new();
                let inspection = {
                    let today = today_berlin();
                    let mut best: Option<(String, String)> = None;
                    for row in checks.get(&cell(&item, &format!("{prefix}_ID"))).into_iter().flatten() {
                        let date: String = cell(row, &format!("{prefix}_PRUEF_DAT")).chars().take(10).collect();
                        if is_shelf_life_check(row, prefix) {
                            if date > expires_on {
                                expires_on = date;
                            }
                            continue;
                        }
                        if date.is_empty() || date > today {
                            continue;
                        }
                        if best.as_ref().is_some_and(|(d, _)| date < *d) {
                            continue;
                        }
                        let until: String = cell(row, &format!("{prefix}_GUELTIG_BD")).chars().take(10).collect();
                        best = Some((date.clone(), if until > date { until } else { String::new() }));
                    }
                    best
                };
                let model = cell(&item, &format!("{prefix}_TYP"));
                let type_name = if !model.is_empty() && models.get(&name).map(|s| s.len()).unwrap_or(0) > 1 {
                    format!("{name} {model}")
                } else {
                    name.clone()
                };
                let quantity = {
                    let q = cell(&item, &format!("{prefix}_ANZAHL"));
                    if q.is_empty() { "1".into() } else { q }
                };
                rows.push(row_json(
                    &archive.key,
                    values_map(&[
                        ("inventoryNumber", inventory_number_equip(prefix, &item)),
                        ("name", name),
                        ("type", type_name),
                        ("category", group_category(&group).unwrap_or(category).to_string()),
                        ("department", archive.label.clone()),
                        ("manufacturer", cell(&item, &format!("{prefix}_HERSTELLER"))),
                        ("serialNumber", cell(&item, &format!("{prefix}_HERST_NR"))),
                        ("barcode", cell(&item, &format!("{prefix}_BARCODE_NR"))),
                        ("location", cell(&item, &format!("{prefix}_STANDORT"))),
                        ("loadingPlace", cell(&item, &format!("{prefix}_ZUTEIL_LADERAUM"))),
                        ("quantity", quantity),
                        ("lastInspection", inspection.as_ref().map(|(d, _)| d.clone()).unwrap_or_default()),
                        ("nextInspection", inspection.as_ref().map(|(_, u)| u.clone()).unwrap_or_default()),
                        ("expiresOn", expires_on),
                    ]),
                ));
            }
        }
    }
    rows
}

pub fn read_clothing(archives: &[TransferArchive]) -> Vec<Value> {
    let mut rows = Vec::new();
    for archive in archives {
        if !archive.has("KLD_STAMM") {
            continue;
        }
        for item in archive.query("select * from KLD_STAMM") {
            let status = cell(&item, "KLD_STATUS").to_lowercase();
            if status == "außer betrieb" || status == "ausser betrieb" || !cell(&item, "KLD_ARCHIV_DAT").is_empty() {
                continue;
            }
            let name = cell(&item, "KLD_BEZEICHNUNG");
            if name.is_empty() {
                continue;
            }
            let issued_on: String = cell(&item, "KLD_ZUTEIL_DAT").chars().take(10).collect();
            let holder = cell(&item, "KLD_ZUTEIL_NAME");
            let inventory = {
                let inv = cell(&item, "KLD_INVENTAR_NR");
                if !inv.is_empty() {
                    inv
                } else {
                    let barcode = cell(&item, "KLD_BARCODE_NR");
                    if !barcode.is_empty() {
                        barcode
                    } else {
                        let number = cell(&item, "KLD_NR");
                        let id = cell(&item, "KLD_ID").replace('-', "");
                        let id: String = id.chars().take(8).collect::<String>().to_lowercase();
                        if number.is_empty() {
                            format!("KLD-{id}")
                        } else {
                            format!("KLD-{number}-{id}")
                        }
                    }
                }
            };
            rows.push(row_json(
                &archive.key,
                values_map(&[
                    ("inventoryNumber", inventory),
                    ("article", name),
                    ("size", cell(&item, "KLD_GROESSE")),
                    ("department", archive.label.clone()),
                    ("manufacturer", cell(&item, "KLD_HERSTELLER")),
                    ("serialNumber", cell(&item, "KLD_HERST_NR")),
                    ("barcode", cell(&item, "KLD_BARCODE_NR")),
                    ("personName", if issued_on.is_empty() { String::new() } else { holder }),
                    ("issuedOn", issued_on),
                ]),
            ));
        }
    }
    rows
}

fn release_status(text: &str) -> &'static str {
    let value = text.to_lowercase();
    if value.contains("abrechnung") {
        "released-billing"
    } else if value.contains("entschädigung") || value.contains("auszahlung") {
        "released-compensation"
    } else {
        "draft"
    }
}

/// Nest `key.replace(/^#\w*\s*/, '').trim()`: `\w` is ASCII only, the prefix must start the untrimmed text.
fn strip_stat_prefix(key: &str) -> &str {
    match key.strip_prefix('#') {
        Some(rest) => rest
            .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_')
            .trim_start()
            .trim(),
        None => key.trim(),
    }
}

fn statistics_columns(key: &str, rescued: &str, dead: &str, animals: &str, incident_type: &str) -> Map<String, Value> {
    let text = strip_stat_prefix(key);
    if text.is_empty() {
        return Map::new();
    }
    // Nest `Number.isInteger(n) && n > 0 ? n : 0`.
    let count = |v: &str| -> i64 {
        match v.trim().parse::<f64>() {
            Ok(n) if n.is_finite() && n.fract() == 0.0 && n > 0.0 && n < 9e15 => n as i64,
            _ => 0,
        }
    };
    let traffic = incident_type.to_lowercase().contains("verkehrsunfall");
    let flag = |b: bool| if b { "ja" } else { "nein" };

    let mut fire_size = String::new();
    let mut technical = String::new();
    let mut false_alarm = String::new();
    let mut own = true;

    static FIRE: std::sync::OnceLock<Vec<(Regex, &str)>> = std::sync::OnceLock::new();
    let fire = FIRE.get_or_init(|| {
        vec![
            (Regex::new(r"(?i)kleinbr(a|ä)nde?\s*a").unwrap(), "small-a"),
            (Regex::new(r"(?i)kleinbr(a|ä)nde?\s*b").unwrap(), "small-b"),
            (Regex::new(r"(?i)mittelbr(a|ä)nd").unwrap(), "medium"),
            (Regex::new(r"(?i)gro(ß|ss)br(a|ä)nd").unwrap(), "large"),
        ]
    });
    let main_type = if let Some((_, size)) = fire.iter().find(|(re, _)| re.is_match(text)) {
        fire_size = (*size).to_string();
        "fire"
    } else if text.to_lowercase().starts_with("fehlalarm") {
        let lower = text.to_lowercase();
        false_alarm = if lower.contains("bma") || lower.contains("brandmelde") {
            "fire-alarm-system"
        } else if lower.contains("böswillig") || lower.contains("boeswillig") || lower.contains("missbr") {
            "malicious"
        } else if lower.contains("täuschung") || lower.contains("taeuschung") || lower.contains("gutgl") {
            "good-faith"
        } else {
            return Map::new();
        }
        .into();
        "false-alarm"
    } else if text.to_lowercase().starts_with("th") {
        static TH: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let th = TH.get_or_init(|| Regex::new(r"(?i)^th\s*([0-9])").unwrap());
        // Nest: a number without a category (TH0, TH9) still falls through to the "Überland" test.
        let category = th.captures(text).and_then(|c| match &c[1] {
            "1" => Some("rescue-persons"),
            "2" => Some("hazardous-materials"),
            "3" => Some("oil-trace"),
            "4" => Some("animal-rescue"),
            "5" => Some("insects"),
            "6" => Some("flood-weather"),
            "7" => Some("storm"),
            "8" => Some("other"),
            _ => None,
        });
        if let Some(category) = category {
            technical = category.into();
            "technical-assistance"
        } else if text.to_lowercase().contains("überland") || text.to_lowercase().contains("ueberland") {
            technical = "other".into();
            own = false;
            "technical-assistance"
        } else {
            return Map::new();
        }
    } else if text.to_lowercase().starts_with("sonstig") {
        "other"
    } else {
        return Map::new();
    };

    values_map(&[
        ("mainType", main_type.into()),
        ("fireSize", fire_size),
        ("technicalCategory", technical),
        ("falseAlarmType", false_alarm),
        ("ownMunicipality", flag(own).into()),
        ("vehicleFire", "nein".into()),
        ("trafficAccident", flag(traffic).into()),
        ("rescued", count(rescued).to_string()),
        ("rescuedSmokeInhalation", "0".into()),
        ("dead", count(dead).to_string()),
        ("animalsRescued", count(animals).to_string()),
    ])
}

fn weather_of(influence: &str, situation: &str) -> Value {
    let text = format!("{influence} {situation}").to_lowercase();
    let pairs: &[(&str, &str)] = &[
        ("regen", "rain"),
        ("niederschlag", "rain"),
        ("schnee", "snow"),
        ("glätte", "snow"),
        ("glaette", "snow"),
        ("eis", "ice"),
        ("glatt", "ice"),
        ("sturm", "storm"),
        ("wind", "storm"),
        ("gewitter", "thunderstorm"),
        ("blitz", "thunderstorm"),
        ("nebel", "fog"),
        ("hitz", "heat"),
        ("heiß", "heat"),
        ("heiss", "heat"),
    ];
    let mut conditions = Vec::new();
    for (pat, cond) in pairs {
        if *pat == "eis" {
            if text.contains("eis") && !text.contains("eisen") {
                conditions.push(*cond);
            }
        } else if text.contains(pat) {
            conditions.push(*cond);
        }
    }
    conditions.sort();
    conditions.dedup();
    let marked = influence.to_lowercase().contains("negativ") || influence.to_lowercase().contains("positiv");
    json!({ "influence": marked || !conditions.is_empty(), "conditions": conditions })
}

fn agency_of(name: &str) -> String {
    let text = name.to_lowercase();
    if text.contains("polizei") {
        "police".into()
    } else if text.contains("notarzt") || text.contains("notärzt") {
        "emergency-doctor".into()
    } else if text.contains("rettung") || text.contains("hubschrauber") || text.split_whitespace().any(|w| w == "rth") {
        "ambulance".into()
    } else if text.split_whitespace().any(|w| w == "thw") {
        "thw".into()
    } else if text.contains("feuerwehr") || text.split_whitespace().any(|w| w == "fw") {
        "neighbouring-brigade".into()
    } else if text.contains("stadtwerke") || text.contains("energieversorger") {
        "utility".into()
    } else {
        name.trim().to_string()
    }
}

fn count_or_text(value: &str) -> (Option<i64>, String) {
    let text = value.trim();
    if text.is_empty() {
        return (None, String::new());
    }
    if text.chars().all(|c| c.is_ascii_digit()) {
        (text.parse().ok(), String::new())
    } else {
        (None, text.to_string())
    }
}

pub fn read_incidents(archives: &[TransferArchive]) -> Vec<Value> {
    let persons = transfer_persons(archives);
    let mut rows = Vec::new();
    for archive in archives {
        if !archive.has("EIN_STAMM") || !archive.has("EIN_PERS") {
            continue;
        }
        let personnel = group_rows(archive.query("select * from EIN_PERS order by EIN_PER_ZEIT_V"), "EIN_INDEX");
        let vehicle_rows = if archive.has("EIN_FAHRZ") {
            group_rows(archive.query("select * from EIN_FAHRZ"), "EIN_INDEX")
        } else {
            HashMap::new()
        };
        let material = if archive.has("EIN_MAT") {
            group_rows(archive.query("select * from EIN_MAT"), "EIN_INDEX")
        } else {
            HashMap::new()
        };
        let agencies = if archive.has("EIN_SOEK") {
            group_rows(archive.query("select * from EIN_SOEK"), "EIN_INDEX")
        } else {
            HashMap::new()
        };
        let parties = if archive.has("EIN_BETR") {
            group_rows(archive.query("select * from EIN_BETR"), "EIN_INDEX")
        } else {
            HashMap::new()
        };
        let mut vehicles: HashMap<String, HashMap<String, String>> = HashMap::new();
        for list in vehicle_rows.values() {
            for v in list {
                vehicles.insert(format!("{}|{}", cell(v, "EIN_INDEX"), cell(v, "EIN_FZG_INDEX")), v.clone());
            }
        }
        for s in archive.query("select * from EIN_STAMM where EIN_ZEIT_V <> '' order by EIN_ZEIT_V") {
            let id = cell(&s, "EIN_ID");
            let crew = personnel.get(&id).cloned().unwrap_or_default();
            let fleet = vehicle_rows.get(&id).cloned().unwrap_or_default();
            let incident_number = {
                let n = cell(&s, "EIN_NR");
                if n.is_empty() { id.clone() } else { n }
            };
            let begin = cell(&s, "EIN_ZEIT_V");
            let key = values_map(&[
                ("department", archive.label.clone()),
                ("incidentNumber", incident_number),
                ("begin", begin),
            ]);
            let situation = {
                let lage = cell(&s, "EIN_LAGE");
                if !lage.is_empty() {
                    lage
                } else if !cell(&s, "EIN_BERICHT").is_empty() {
                    "siehe Bericht".into()
                } else {
                    String::new()
                }
            };
            let departed = {
                let mut times: Vec<_> = fleet.iter().map(|v| cell(v, "EIN_FZG_ZEIT_AUS")).filter(|t| !t.is_empty()).collect();
                times.sort();
                times.into_iter().next().unwrap_or_default()
            };
            let keyword = {
                let a = cell(&s, "EIN_ALARMSTICHWORT");
                if !a.is_empty() {
                    a
                } else {
                    let b = cell(&s, "EIN_ART");
                    if !b.is_empty() { b } else { cell(&s, "EIN_KATEGORIE_OW") }
                }
            };
            let city = {
                let c = cell(&s, "EIN_ORT_ORT");
                if c.is_empty() { cell(&s, "EIN_ORT") } else { c }
            };
            let object = {
                let a = cell(&s, "EIN_ORT_ZUSATZ");
                if a.is_empty() { cell(&s, "EIN_ORT_OBJEKT") } else { a }
            };
            let equipment = material
                .get(&id)
                .into_iter()
                .flatten()
                .filter_map(|r| {
                    let name = cell(r, "EIN_MAT_BEZEICHNUNG");
                    if name.is_empty() {
                        return None;
                    }
                    let count = [cell(r, "EIN_MAT_ANZAHL"), cell(r, "EIN_MAT_EINHEIT")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ");
                    let inventory = cell(r, "EIN_MAT_INVENTAR_NR");
                    let mut line = String::new();
                    if !count.is_empty() {
                        line.push_str(&count);
                        line.push(' ');
                    }
                    line.push_str(&name);
                    if !inventory.is_empty() {
                        line.push_str(&format!(" ({inventory})"));
                    }
                    Some(line)
                })
                .collect::<Vec<_>>()
                .join("\n");
            let agency_list: Vec<Value> = agencies
                .get(&id)
                .into_iter()
                .flatten()
                .filter_map(|r| {
                    let name = cell(r, "EIN_SOEK_BEZEICHNUNG");
                    if name.is_empty() {
                        return None;
                    }
                    let (forces, ft) = count_or_text(&cell(r, "EIN_SOEK_BESATZUNG"));
                    let (vehicles_n, vt) = count_or_text(&cell(r, "EIN_SOEK_FAHRZEUG"));
                    let notes = [ft, vt].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", ");
                    Some(json!({
                        "organization": agency_of(&name),
                        "forces": forces,
                        "vehicles": vehicles_n,
                        "notes": notes,
                    }))
                })
                .collect();
            let party_list: Vec<Value> = parties
                .get(&id)
                .into_iter()
                .flatten()
                .filter_map(|r| {
                    let person = [cell(r, "EIN_BETR_VORNAME"), cell(r, "EIN_BETR_NACHNAME")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ");
                    let name = if person.is_empty() { cell(r, "EIN_BETR_FIRMA") } else { person };
                    if name.is_empty() {
                        return None;
                    }
                    let role = if r.get("EIN_BETR_MERKMAL_ZE").map(String::as_str) == Some("1") {
                        "witness"
                    } else if r.get("EIN_BETR_MERKMAL_VE").map(String::as_str) == Some("1") {
                        "causer"
                    } else if r.get("EIN_BETR_MERKMAL_ME").map(String::as_str) == Some("1") {
                        "caller"
                    } else if r.get("EIN_BETR_MERKMAL_EI").map(String::as_str) == Some("1") {
                        "owner"
                    } else if r.get("EIN_BETR_MERKMAL_GE").map(String::as_str) == Some("1") {
                        "injured-party"
                    } else {
                        "other"
                    };
                    let phone = {
                        let a = cell(r, "EIN_BETR_TEL_PRIV");
                        if !a.is_empty() {
                            a
                        } else {
                            let b = cell(r, "EIN_BETR_MOB_PRIV");
                            if !b.is_empty() { b } else { cell(r, "EIN_BETR_TEL_GES") }
                        }
                    };
                    Some(json!({
                        "role": role,
                        "name": name,
                        "street": cell(r, "EIN_BETR_STRASSE"),
                        "postalCode": cell(r, "EIN_BETR_PLZ"),
                        "city": cell(r, "EIN_BETR_ORT"),
                        "phone": phone,
                        "licensePlate": cell(r, "EIN_BETR_KENNZEICHEN"),
                        "notes": if r.get("EIN_BETR_MERKMAL_KO").map(String::as_str) == Some("1") { "kostenpflichtig" } else { "" },
                    }))
                })
                .collect();

            let mut report = key.clone();
            report.insert("dispatchNumber".into(), json!(cell(&s, "EIN_LS_NR")));
            report.insert("end".into(), json!(cell(&s, "EIN_ZEIT_B")));
            report.insert("departed".into(), json!(departed));
            report.insert("keyword".into(), json!(keyword));
            report.insert("message".into(), json!(cell(&s, "EIN_ERLAEUTERUNG")));
            report.insert("street".into(), json!(cell(&s, "EIN_ORT_STRASSE")));
            report.insert("postalCode".into(), json!(cell(&s, "EIN_ORT_PLZ")));
            report.insert("city".into(), json!(city));
            report.insert("district".into(), json!(cell(&s, "EIN_ORT_ORTSTEIL")));
            report.insert("object".into(), json!(object));
            report.insert("primary".into(), json!(transfer_flag(s.get("EIN_MERKMAL_ST_GLOBAL").map(String::as_str))));
            report.insert("status".into(), json!(release_status(&cell(&s, "EIN_ZUSATZ_2"))));
            report.insert("situation".into(), json!(situation));
            report.insert("actions".into(), json!(cell(&s, "EIN_VERLAUF")));
            report.insert("narrative".into(), json!(cell(&s, "EIN_BERICHT")));
            report.insert("remark".into(), json!(cell(&s, "EIN_BEMERKUNG")));
            report.insert("cause".into(), json!(cell(&s, "EIN_URSACHE")));
            report.insert("commander".into(), json!(cell(&s, "EIN_LEITUNG")));
            report.insert("equipment".into(), json!(equipment));
            report.insert("weather".into(), json!(weather_of(&cell(&s, "EIN_WETTEREINFLUSS"), &cell(&s, "EIN_WETTERLAGE")).to_string()));
            report.insert("agencies".into(), json!(serde_json::to_string(&agency_list).unwrap_or_else(|_| "[]".into())));
            report.insert("involved".into(), json!(serde_json::to_string(&party_list).unwrap_or_else(|_| "[]".into())));
            for (k, v) in statistics_columns(
                &cell(&s, "EIN_STATISTIK"),
                &cell(&s, "EIN_RETTUNG_P_S"),
                &cell(&s, "EIN_VERLUSTE_S"),
                &cell(&s, "EIN_RETTUNG_T_S"),
                &cell(&s, "EIN_ART"),
            ) {
                report.insert(k, v);
            }
            report.insert("chargeable".into(), json!(transfer_flag(s.get("EIN_MERKMAL_KO").map(String::as_str))));
            rows.push(row_json(&archive.key, report));

            let linked: HashSet<String> = crew.iter().map(|p| cell(p, "EIN_FZG_INDEX")).filter(|x| !x.is_empty()).collect();
            for p in &crew {
                let person = persons.get(&cell(p, "EIN_PER_INDEX"));
                let vehicle = {
                    let idx = cell(p, "EIN_FZG_INDEX");
                    if idx.is_empty() {
                        None
                    } else {
                        vehicles.get(&format!("{id}|{idx}"))
                    }
                };
                let vehicle_name = {
                    let a = cell(p, "EIN_FZG_RUFNAME");
                    if a.is_empty() { cell(p, "EIN_FZG_BEZEICHNUNG") } else { a }
                };
                let mut vals = key.clone();
                vals.insert(
                    "personName".into(),
                    json!(person.map(transfer_person_name).unwrap_or_else(|| cell(p, "EIN_PER_NAME"))),
                );
                vals.insert("from".into(), json!(cell(p, "EIN_PER_ZEIT_V")));
                vals.insert("to".into(), json!(cell(p, "EIN_PER_ZEIT_B")));
                vals.insert("vehicle".into(), json!(vehicle_name));
                vals.insert("vehicleAlarmedAt".into(), json!(vehicle.map(|v| cell(v, "EIN_FZG_ZEIT_ALARM")).unwrap_or_default()));
                vals.insert("vehicleDepartedAt".into(), json!(vehicle.map(|v| cell(v, "EIN_FZG_ZEIT_AUS")).unwrap_or_default()));
                vals.insert("vehicleReturnedAt".into(), json!(vehicle.map(|v| cell(v, "EIN_FZG_ZEIT_EIN")).unwrap_or_default()));
                vals.insert("vehicleKilometres".into(), json!(vehicle.map(|v| cell(v, "EIN_FZG_KILOMETER")).unwrap_or_default()));
                vals.insert("standby".into(), json!(transfer_flag(p.get("EIN_PER_MERKMAL_BE").map(String::as_str))));
                vals.insert("breathing".into(), json!(transfer_flag(p.get("EIN_PER_MERKMAL_AS").map(String::as_str))));
                vals.insert("lossOfEarnings".into(), json!(transfer_flag(p.get("EIN_PER_MERKMAL_VA").map(String::as_str))));
                vals.insert("function".into(), json!(cell(p, "EIN_PER_AUFGABE")));
                rows.push(row_json(&archive.key, vals));
            }
            for v in &fleet {
                let idx = cell(v, "EIN_FZG_INDEX");
                if linked.contains(&idx) {
                    continue;
                }
                let name = {
                    let a = cell(v, "EIN_FZG_RUFNAME");
                    if a.is_empty() { cell(v, "EIN_FZG_BEZEICHNUNG") } else { a }
                };
                if name.is_empty() {
                    continue;
                }
                let mut vals = key.clone();
                vals.insert("vehicle".into(), json!(name));
                vals.insert("vehicleAlarmedAt".into(), json!(cell(v, "EIN_FZG_ZEIT_ALARM")));
                vals.insert("vehicleDepartedAt".into(), json!(cell(v, "EIN_FZG_ZEIT_AUS")));
                vals.insert("vehicleReturnedAt".into(), json!(cell(v, "EIN_FZG_ZEIT_EIN")));
                vals.insert("vehicleKilometres".into(), json!(cell(v, "EIN_FZG_KILOMETER")));
                rows.push(row_json(&archive.key, vals));
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(tables: &[(&str, Vec<HashMap<String, String>>)]) -> TransferArchive {
        TransferArchive::from_tables("test", "Test", tables)
    }

    fn device(values: &[(&str, &str)]) -> HashMap<String, String> {
        let mut row: HashMap<String, String> = [
            ("GAS_ID", uuid::Uuid::now_v7().to_string()),
            ("GAS_NR", "1".into()),
            ("GAS_STATUS", String::new()),
            ("GAS_ARCHIV_DAT", String::new()),
            ("GAS_TYP", String::new()),
            ("GAS_GRUPPE", "Gruppe".into()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        for (key, value) in values {
            row.insert(format!("GAS_{key}"), value.to_string());
        }
        row
    }

    fn types(rows: &[Value]) -> Vec<String> {
        rows.iter().map(|r| r["values"]["type"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn names_the_equipment_type_after_the_model_where_a_designation_has_several_models() {
        let rows = read_equipment(&[
            archive(&[(
                "GAS_STAMM",
                vec![
                    device(&[("BEZEICHNUNG", "Feuerlöscher"), ("TYP", "12kg ABC Pulver")]),
                    device(&[("BEZEICHNUNG", "Feuerlöscher"), ("TYP", "5kg B Kohlendioxid")]),
                    device(&[("BEZEICHNUNG", "Feuerlöscher"), ("TYP", "")]),
                    device(&[("BEZEICHNUNG", "AirGo"), ("TYP", "")]),
                    device(&[("BEZEICHNUNG", "Kombinationsfilter"), ("TYP", "10097232")]),
                ],
            )]),
            archive(&[("GAS_STAMM", vec![device(&[("BEZEICHNUNG", "Feuerlöscher"), ("TYP", "5kg B Kohlendioxid")])])]),
        ]);
        assert_eq!(
            types(&rows),
            vec![
                "Feuerlöscher 12kg ABC Pulver",
                "Feuerlöscher 5kg B Kohlendioxid",
                "Feuerlöscher",
                "AirGo",
                "Kombinationsfilter",
                "Feuerlöscher 5kg B Kohlendioxid",
            ]
        );
    }

    #[test]
    fn keeps_the_designation_as_name_and_leaves_out_retired_devices_when_counting_models() {
        let rows = read_equipment(&[archive(&[(
            "GAS_STAMM",
            vec![
                device(&[("BEZEICHNUNG", "Altair-CO"), ("TYP", "Altair CO 30/60ppm")]),
                device(&[("BEZEICHNUNG", "Altair-CO"), ("TYP", "ALTAIR 2X CO"), ("STATUS", "außer Betrieb")]),
            ],
        )])]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["values"]["name"], "Altair-CO");
        assert_eq!(rows[0]["values"]["type"], "Altair-CO");
    }

    #[test]
    fn reads_shelf_life_checks_as_the_latest_expiry_date_and_not_as_inspections() {
        let check = |index: &str, short: &str, long: &str, date: &str| {
            HashMap::from([
                ("GAS_INDEX".to_string(), index.to_string()),
                ("GAS_PRUEF_KURZ".to_string(), short.to_string()),
                ("GAS_PRUEF_LANG".to_string(), long.to_string()),
                ("GAS_PRUEF_DAT".to_string(), date.to_string()),
            ])
        };
        let hood = device(&[("BEZEICHNUNG", "Fluchthaube")]);
        let index = hood["GAS_ID"].clone();
        let rows = read_equipment(&[archive(&[
            ("GAS_STAMM", vec![hood]),
            (
                "GAS_PRUEF",
                vec![
                    check(&index, "Sicht", "Sichtprüfung", "2025-03-01"),
                    check(&index, "Haltbarkeit", "", "2028-05-01"),
                    check(&index, "", " HALTBAR bis", "2031-06-30"),
                    check(&index, "Haltbarkeit", "", "2026-01-01"),
                ],
            ),
        ])]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["values"]["expiresOn"], "2031-06-30");
        assert_eq!(rows[0]["values"]["lastInspection"], "2025-03-01");
    }

    fn columns(key: &str, rescued: &str, dead: &str, animals: &str, incident_type: &str) -> Map<String, Value> {
        statistics_columns(key, rescued, dead, animals, incident_type)
    }

    fn of(map: &Map<String, Value>, field: &str) -> String {
        map.get(field).and_then(Value::as_str).unwrap_or("<missing>").to_string()
    }

    #[test]
    fn reads_fires_by_size() {
        for (key, size) in [("#L Kleinbrände A", "small-a"), ("#L Kleinbrände B", "small-b"), ("#L Mittelbrände", "medium"), ("#L Großbrände", "large")] {
            let c = columns(key, "", "", "", "");
            assert_eq!((of(&c, "mainType"), of(&c, "fireSize")), ("fire".to_string(), size.to_string()), "{key}");
        }
    }

    #[test]
    fn reads_technical_assistance_with_counts_and_traffic_accidents() {
        let c = columns("#L TH1-Menschenrettung\n", "2", "1", "", "Verkehrsunfall");
        assert_eq!(of(&c, "mainType"), "technical-assistance");
        assert_eq!(of(&c, "technicalCategory"), "rescue-persons");
        assert_eq!((of(&c, "rescued"), of(&c, "dead")), ("2".to_string(), "1".to_string()));
        assert_eq!((of(&c, "trafficAccident"), of(&c, "ownMunicipality")), ("ja".to_string(), "ja".to_string()));
        let c = columns("#L TH4-Tierrettung ohne 5", "", "", "1", "");
        assert_eq!((of(&c, "technicalCategory"), of(&c, "animalsRescued")), ("animal-rescue".to_string(), "1".to_string()));
        assert_eq!(of(&columns("#L TH8-sonstiger Art", "", "", "", ""), "technicalCategory"), "other");
        let c = columns("#L TH-Überlandhilfe", "", "", "", "");
        assert_eq!((of(&c, "technicalCategory"), of(&c, "ownMunicipality")), ("other".to_string(), "nein".to_string()));
    }

    #[test]
    fn reads_false_alarms_and_other_incidents() {
        let c = columns("#L Fehlalarm.BMA", "", "", "", "");
        assert_eq!((of(&c, "mainType"), of(&c, "falseAlarmType")), ("false-alarm".to_string(), "fire-alarm-system".to_string()));
        assert_eq!(of(&columns("#L Fehlalarm.Täuschungsalarm", "", "", "", ""), "falseAlarmType"), "good-faith");
        assert_eq!(of(&columns("#L Sonstige Einsätze", "", "", "", ""), "mainType"), "other");
    }

    #[test]
    fn ignores_empty_and_unknown_keys() {
        assert!(columns("", "", "", "", "").is_empty());
        assert!(columns("#L Irgendwas", "", "", "", "").is_empty());
        assert!(columns("#L Fehlalarm.Unbekannt", "", "", "", "").is_empty());
    }

    #[test]
    fn gives_the_columns_of_the_profile_incidents_personnel() {
        let c = columns("#L TH-Überlandhilfe", "1", "", "", "");
        assert_eq!(of(&c, "mainType"), "technical-assistance");
        assert_eq!(of(&c, "technicalCategory"), "other");
        assert_eq!(of(&c, "ownMunicipality"), "nein");
        assert_eq!(of(&c, "rescued"), "1");
    }

    #[test]
    fn follows_the_javascript_details_of_the_key_and_counts() {
        // `/^#\w*\s*/`: only a prefix at the very start counts; `\w` is ASCII.
        assert!(columns(" #L Sonstige Einsätze", "", "", "", "").is_empty());
        // A number without a category still falls through to the "Überland" test.
        assert_eq!(of(&columns("#L TH9 Überlandhilfe", "", "", "", ""), "ownMunicipality"), "nein");
        assert!(columns("#L TH9", "", "", "", "").is_empty());
        // `Number.isInteger(n) && n > 0`.
        let c = columns("#L Mittelbrände", "1.0", "-2", "x", "");
        assert_eq!((of(&c, "rescued"), of(&c, "dead"), of(&c, "animalsRescued")), ("1".to_string(), "0".to_string(), "0".to_string()));
    }

    fn person_row(prefix: &str, id: &str, first: &str, last: &str, extra: &[(&str, &str)]) -> HashMap<String, String> {
        let mut row: HashMap<String, String> = [("ID", id), ("VORNAME", first), ("NACHNAME", last), ("GEB_DAT", "2000-02-02")]
            .into_iter()
            .map(|(k, v)| (format!("{prefix}_{k}"), v.to_string()))
            .collect();
        for (key, value) in extra {
            row.insert(format!("{prefix}_{key}"), value.to_string());
        }
        row
    }

    fn values(row: &Value) -> HashMap<String, String> {
        row["values"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect()
    }

    #[test]
    fn a_person_in_several_archives_gets_the_main_row_and_one_membership_per_further_archive() {
        let youth = TransferArchive::from_tables(
            "02",
            "Gesamt-Jugendfeuerwehr",
            &[("JUG_STAMM", vec![person_row("JUG", "J1", "Eva", "Neu", &[("AKTIV_VD", "2010-05-01")])])],
        );
        let operational = TransferArchive::from_tables(
            "01",
            "Abt. Erbach",
            &[("PER_STAMM", vec![person_row("PER", "P1", "Eva", "Neu", &[("AKTIV_VD", "2018-06-01")])])],
        );
        let rows = read_persons(&[youth, operational]);
        assert_eq!(rows.len(), 2);
        // Main row: the operational archive; no sum of both.
        assert_eq!(rows[0]["archive"], "01");
        let main = values(&rows[0]);
        assert_eq!((main["department"].as_str(), main["joinedOn"].as_str(), main["leftOn"].as_str()), ("Abt. Erbach", "2018-06-01", ""));
        assert!(!main.contains_key("additionalMembership"));
        // The open youth membership ends where the operational one starts.
        assert_eq!(rows[1]["archive"], "02");
        let extra = values(&rows[1]);
        assert_eq!(extra["additionalMembership"], "ja");
        assert_eq!((extra["department"].as_str(), extra["joinedOn"].as_str(), extra["leftOn"].as_str()), ("Gesamt-Jugendfeuerwehr", "2010-05-01", "2018-06-01"));
    }

    #[test]
    fn a_further_membership_keeps_the_exit_date_of_its_archive_and_makes_up_no_dates() {
        let old = TransferArchive::from_tables(
            "01",
            "Abt. Alt",
            &[("PER_STAMM", vec![person_row("PER", "P1", "Karl", "Alt", &[("AKTIV_VD", "1975-01-01"), ("AKTIV_BD", "2010-12-31"), ("ARCHIV_DAT", "2011-01-01 00:00:00")])])],
        );
        let veterans = TransferArchive::from_tables(
            "11",
            "Altersabt. Alt",
            &[("PER_STAMM", vec![person_row("PER", "P2", "Karl", "Alt", &[("AKTIV_VD", "2011-01-01")])])],
        );
        let none = TransferArchive::from_tables("03", "Führungsgruppe", &[("PER_STAMM", vec![person_row("PER", "P3", "Karl", "Alt", &[])])]);
        let rows = read_persons(&[old, veterans, none]);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["archive"], "11");
        let old = values(&rows[1]);
        assert_eq!((old["joinedOn"].as_str(), old["leftOn"].as_str()), ("1975-01-01", "2010-12-31"));
        let unknown = values(&rows[2]);
        assert_eq!((unknown["joinedOn"].as_str(), unknown["leftOn"].as_str()), ("", ""));
    }

    #[test]
    fn a_person_of_one_archive_stays_one_row() {
        let a = TransferArchive::from_tables("01", "Abt. A", &[("PER_STAMM", vec![person_row("PER", "P1", "Ada", "Solo", &[])])]);
        let rows = read_persons(&[a]);
        assert_eq!(rows.len(), 1);
        assert!(!values(&rows[0]).contains_key("additionalMembership"));
    }
}
