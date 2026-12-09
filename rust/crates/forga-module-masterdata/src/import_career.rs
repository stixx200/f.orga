//! Career import (`masterdata.career`) – Nest `CareerImport.run`.
//!
//! Qualifications, course attendances, ranks, honors and offices of persons, e.g. courses and history of MP-Feuer.
//! A course name matching no qualification but a course of the course catalog, or mapped to a course
//! (`course:<key>`), becomes a passed attendance granting the course's qualifications; a collective course like
//! "other course" keeps the name as description and grants nothing else. Existing entries with the same date stay
//! unchanged.
//!

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::http::StatusCode;
use chrono::{Datelike, NaiveDate, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::access::{can_anywhere, can_for_departments};
use forga_core::history::{self, HistoryActor, HistoryParent};
use forga_core::import_normalize::parse_date;
use forga_core::import_run::{
    ImportProfileRunner, ImportRow, ImportRunError, ImportRunFuture, ImportRunInput, ImportRunResult,
    SharedRunner, ValueMappings,
};
use serde_json::{json, Value};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

/// Prefix of a mapping target that names a course of the course catalog (`COURSE_TARGET_PREFIX`).
const COURSE_TARGET_PREFIX: &str = "course:";
const CAREER_KINDS: [&str; 4] = ["qualification", "rank", "honor", "office"];
const WRITE: &str = "masterdata.persons.write";
const CATALOGS_MANAGE: &str = "masterdata.catalogs.manage";
const PERSON_TABLE: &str = "masterdata.person";
const QUALIFICATION_TABLE: &str = "masterdata.person_qualification";
const RANK_TABLE: &str = "masterdata.rank_assignment";
const HONOR_TABLE: &str = "masterdata.honor_award";
const OFFICE_TABLE: &str = "masterdata.office_assignment";
const ATTENDANCE_TABLE: &str = "masterdata.course_attendance";
const CATALOG_TABLE: &str = "masterdata.catalog_entry";
const QUALIFICATION_RENAMES: &[(&str, &str)] = &[("personId", "person"), ("courseAttendanceId", "courseAttendance")];
const RANK_RENAMES: &[(&str, &str)] = &[("personId", "person")];
const HONOR_RENAMES: &[(&str, &str)] = &[("personId", "person")];
const OFFICE_RENAMES: &[(&str, &str)] = &[("personId", "person"), ("departmentId", "department")];
const ATTENDANCE_RENAMES: &[(&str, &str)] = &[("personId", "person"), ("courseId", "course"), ("runId", "run")];

pub fn runner() -> SharedRunner {
    Arc::new(CareerRunner)
}

struct CareerRunner;

impl ImportProfileRunner for CareerRunner {
    fn run<'a>(
        &'a self,
        pool: &'a PgPool,
        rows: Vec<ImportRow>,
        input: ImportRunInput,
    ) -> ImportRunFuture<'a> {
        Box::pin(async move { run_career(pool, rows, input).await })
    }
}

fn internal<E: std::fmt::Debug>(error: E) -> ImportRunError {
    tracing::error!(?error, "import step failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal")
}

fn berlin_today() -> String {
    Utc::now().with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

fn is_real_date(value: &str) -> bool {
    NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
}

/// Adds months to a `YYYY-MM-DD` date; the day is clamped to the end of the target month (Nest `addMonths`).
fn add_months(date: &str, months: i64) -> Option<String> {
    let start = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let total = i64::from(start.year()) * 12 + i64::from(start.month0()) + months;
    let year = i32::try_from(total.div_euclid(12)).ok()?;
    let month = u32::try_from(total.rem_euclid(12)).ok()? + 1;
    let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    let last_day = NaiveDate::from_ymd_opt(next_year, next_month, 1)?.pred_opt()?.day();
    Some(NaiveDate::from_ymd_opt(year, month, start.day().min(last_day))?.format("%Y-%m-%d").to_string())
}

// ---------------------------------------------------------------------------------------------------------------
// Catalog matching (Nest `matchCatalog`)
// ---------------------------------------------------------------------------------------------------------------

const STOP_WORDS: [&str; 9] = ["in", "der", "des", "die", "und", "auf", "bw", "kreisebene", "kre"];
// "lehrgang" is a stop word as well (kept apart for readability of the list above).
const STOP_WORD_COURSE: &str = "lehrgang";

fn is_ascii_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `text.replace(/\/-?(frau|in)\b/g, '')` for an already lower-cased text.
fn without_gender_forms(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '/' {
            let mut j = i + 1;
            if chars.get(j) == Some(&'-') {
                j += 1;
            }
            let rest: String = chars[j.min(chars.len())..].iter().take(4).collect();
            let length = if rest.starts_with("frau") {
                4
            } else if rest.starts_with("in") {
                2
            } else {
                0
            };
            if length > 0 && chars.get(j + length).map_or(true, |c| !is_ascii_word(*c)) {
                i = j + length;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// `text.replace(/\([^)]*\)/g, ' ')`.
fn without_brackets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '(' {
            if let Some(close) = text[i..].find(')') {
                out.push(' ');
                let end = i + close;
                while chars.peek().is_some_and(|(k, _)| *k <= end) {
                    chars.next();
                }
                continue;
            }
        }
        out.push(c);
    }
    out
}

/// Token all spellings of the deputy qualifier are normalised to ("Stellv.", "Stv.", "stellvertretender", …).
const DEPUTY_TOKEN: &str = "stv";

/// Role qualifiers of the text that the catalog entry must carry too, otherwise the entry names another role.
const ROLE_QUALIFIERS: [&str; 1] = [DEPUTY_TOKEN];

fn is_deputy_spelling(word: &str) -> bool {
    matches!(word, "stellv" | "stv" | "stellvertreter" | "stellvertreterin")
        || (word.starts_with("stellvertretende") && word.len() <= "stellvertretenden".len() + 1)
}

/// Words of a name without gender forms ("/-frau", "/-in") and filler words; `brackets` also drops "(…)".
fn words(text: &str, brackets: bool) -> HashSet<String> {
    let mut value = without_gender_forms(&text.to_lowercase());
    if brackets {
        value = without_brackets(&value);
    }
    let tokens: Vec<&str> = value
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, 'ä' | 'ö' | 'ü' | 'ß')))
        .filter(|w| !w.is_empty() && !STOP_WORDS.contains(w) && *w != STOP_WORD_COURSE)
        .collect();
    let mut out = HashSet::new();
    for (i, token) in tokens.iter().enumerate() {
        if is_deputy_spelling(token) {
            out.insert(DEPUTY_TOKEN.to_string());
        } else if token.chars().all(|c| c.is_ascii_digit()) && tokens.get(i + 1).is_some_and(|n| is_deputy_spelling(n)) {
            // Ordinal in front of the deputy qualifier ("2. Stellv. Kommandant"): the catalog has no first/second deputy.
        } else {
            out.insert(token.to_string());
        }
    }
    out
}

/// Index of the catalog entry (by its names: key, German and English name, abbreviation) for a name from another
/// program, e.g. "Truppführer, Lehrgang auf Kreisebene" → "Truppführer". Only unique matches count.
fn match_catalog(entries: &[&[String]], text: &str) -> Option<usize> {
    let wanted = words(text, false);
    if wanted.is_empty() {
        return None;
    }
    let exact: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, names)| names.iter().any(|n| words(n, false) == wanted))
        .map(|(i, _)| i)
        .collect();
    if exact.len() == 1 {
        return Some(exact[0]);
    }
    if exact.len() > 1 {
        return None;
    }
    // All words of the entry appear in the text; the most specific entry wins.
    let loose = words(text, true);
    let mut contained: Vec<(usize, usize)> = entries
        .iter()
        .enumerate()
        .map(|(i, names)| {
            let size = names
                .iter()
                .map(|n| words(n, true))
                .filter(|w| !w.is_empty() && w.iter().all(|x| loose.contains(x)))
                // A qualifier of the text (e.g. deputy) must not get lost: "Stellv. X" never maps to "X".
                .filter(|w| ROLE_QUALIFIERS.iter().all(|q| !loose.contains(*q) || w.contains(*q)))
                .map(|w| w.len())
                .max()
                .unwrap_or(0);
            (i, size)
        })
        .filter(|(_, size)| *size > 0)
        .collect();
    contained.sort_by(|a, b| b.1.cmp(&a.1));
    match contained.as_slice() {
        [] => None,
        [only] => Some(only.0),
        [first, second, ..] if first.1 > second.1 => Some(first.0),
        _ => None,
    }
}

/// Key for a new catalog entry from its name, e.g. "Motorsägen-Grundlehrgang" → `motorsaegen-grundlehrgang`.
fn new_key(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let lowered = name.to_lowercase().replace('ä', "ae").replace('ö', "oe").replace('ü', "ue").replace('ß', "ss");
    let mut dashed = String::new();
    for c in lowered.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            dashed.push(c);
        } else if !dashed.ends_with('-') {
            dashed.push('-');
        }
    }
    let trimmed: String = dashed.trim_matches('-').chars().take(60).collect();
    let base = if trimmed.is_empty() { "entry".to_string() } else { trimmed };
    let mut key = base.clone();
    let mut n = 2;
    while taken(&key) {
        key = format!("{base}-{n}");
        n += 1;
    }
    key
}

/// "Last first" in any order: lower-case words sorted and joined.
fn name_key(text: &str) -> String {
    let lowered = text.to_lowercase();
    let mut parts: Vec<&str> = lowered.split(|c: char| c.is_whitespace() || c == ',').filter(|p| !p.is_empty()).collect();
    parts.sort_unstable();
    parts.join(" ")
}

/// `^(abteilung|abt\.?)\s*` removed (text is lower-case).
fn strip_department_prefix(text: &str) -> String {
    let rest = if let Some(r) = text.strip_prefix("abteilung") {
        r
    } else if let Some(r) = text.strip_prefix("abt") {
        r.strip_prefix('.').unwrap_or(r)
    } else {
        text
    };
    rest.trim_start().to_string()
}

#[derive(PartialEq, Clone, Copy)]
enum Kind {
    Qualification,
    Rank,
    Honor,
    Office,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Qualification => "qualification",
            Kind::Rank => "rank",
            Kind::Honor => "honor",
            Kind::Office => "office",
        }
    }
}

/// The kind of the row's "kind" text; the first pattern that matches wins (order as in Nest).
fn kind_of(text: &str) -> Option<Kind> {
    let t = text.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    if has(&["amt", "office", "funktion"]) {
        Some(Kind::Office)
    } else if has(&["lehrg", "qualifi", "ausbild", "course"]) {
        Some(Kind::Qualification)
    } else if has(&["dienstgrad", "rank", "beförder", "befoerder"]) {
        Some(Kind::Rank)
    } else if has(&["ehrung", "honor", "honour", "auszeichnung"]) {
        Some(Kind::Honor)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Data in memory
// ---------------------------------------------------------------------------------------------------------------

struct CatalogRec {
    kind: String,
    key: String,
    attributes: Value,
    active: bool,
    names: Vec<String>,
}

impl CatalogRec {
    fn new(kind: &str, key: &str, name_de: &str, name_en: &str, attributes: Value, active: bool) -> Self {
        let abbreviation = attributes.get("abbreviation").and_then(Value::as_str).unwrap_or("");
        let names = [key, name_de, name_en, abbreviation].into_iter().filter(|n| !n.is_empty()).map(str::to_string).collect();
        Self { kind: kind.to_string(), key: key.to_string(), attributes, active, names }
    }

    fn validity_months(&self) -> Option<i64> {
        self.attributes.get("validityMonths").and_then(Value::as_i64).filter(|m| *m != 0)
    }
}

struct CourseRec {
    id: Uuid,
    key: String,
    name_de: String,
    name_en: String,
    describe: bool,
    grants: Vec<String>,
    names: Vec<String>,
}

struct Qualification {
    qualification: String,
    acquired_on: String,
    valid_until: Option<String>,
}

struct PersonRec {
    id: Uuid,
    personnel_number: Option<String>,
    first_name: String,
    last_name: String,
    birth_date: Option<String>,
    status: String,
    /// Memberships: department, from, to.
    memberships: Vec<(Uuid, String, Option<String>)>,
    qualifications: Vec<Qualification>,
    ranks: Vec<(String, String)>,
    honors: Vec<(String, String)>,
    offices: Vec<(String, String)>,
}

impl PersonRec {
    /// Nest `departmentsOf` for write checks.
    fn departments_of(&self, today: &str) -> Vec<String> {
        let current: Vec<&(Uuid, String, Option<String>)> = self
            .memberships
            .iter()
            .filter(|(_, from, to)| from.as_str() <= today && to.as_deref().map_or(true, |t| t >= today))
            .collect();
        let selected: Vec<&(Uuid, String, Option<String>)> =
            if !current.is_empty() || self.status != "left" {
                current
            } else {
                self.memberships.iter().collect()
            };
        let mut ids: Vec<String> = selected.iter().map(|(d, _, _)| d.to_string()).collect();
        ids.sort();
        ids.dedup();
        ids
    }

    /// Qualifications valid on the date (Nest `validQualifications`).
    fn valid_qualifications(&self, date: &str) -> HashSet<&str> {
        self.qualifications
            .iter()
            .filter(|q| q.acquired_on.as_str() <= date && q.valid_until.as_deref().map_or(true, |v| v >= date))
            .map(|q| q.qualification.as_str())
            .collect()
    }
}

struct AttendanceRec {
    person_id: Uuid,
    course_id: Uuid,
    starts_on: String,
    description: String,
}

struct DepartmentRec {
    id: Uuid,
    name: String,
    short_name: String,
}

/// Department by its name or short name; a leading "Abteilung" is ignored.
fn department_id(departments: &[DepartmentRec], name: &str) -> Option<Uuid> {
    let text = name.trim().to_lowercase();
    let stripped = strip_department_prefix(&text);
    departments
        .iter()
        .find(|d| [&d.name, &d.short_name].iter().any(|n| n.to_lowercase() == text || n.to_lowercase() == stripped))
        .map(|d| d.id)
}

fn message(code: &str, params: Value) -> Value {
    json!({ "code": code, "params": params })
}

fn row_result(row: u32, action: &str, label: &str, messages: Vec<Value>) -> Value {
    json!({ "row": row, "action": action, "label": label, "messages": messages })
}

/// Description of an attendance of the course (Nest `attendanceDescription`): for a collective course the trimmed name
/// of the actual course (at most 200 characters), `None` when it is missing or only repeats the course itself; empty
/// for other courses.
fn attendance_description(course: &CourseRec, text: &str) -> Option<String> {
    if !course.describe {
        return Some(String::new());
    }
    let description: String = text.trim().chars().take(200).collect();
    if description.is_empty()
        || [&course.key, &course.name_de, &course.name_en].iter().any(|n| n.to_lowercase() == description.to_lowercase())
    {
        return None;
    }
    Some(description)
}

/// A passed attendance of the course on the date, like one entered by hand but without events (imported history, so
/// no course allowance): a collective course keeps the imported name as description, other courses grant their
/// qualifications the person does not hold validly yet. The same person, course, date and description is
/// `unchanged`; another passed attendance of the course (with the same description) is an error.
#[allow(clippy::too_many_arguments)]
async fn attend(
    tx: &mut PgConnection,
    dry_run: bool,
    actor: &HistoryActor,
    person: &mut PersonRec,
    course: &CourseRec,
    name: &str,
    date: &str,
    valid_until: Option<&str>,
    catalog: &[CatalogRec],
    attendances: &mut Vec<AttendanceRec>,
) -> Result<Result<&'static str, &'static str>, ImportRunError> {
    let Some(description) = attendance_description(course, name) else {
        return Ok(Err("masterdata.descriptionRequired"));
    };
    let passed: Vec<&AttendanceRec> = attendances
        .iter()
        .filter(|a| a.person_id == person.id && a.course_id == course.id && (!course.describe || a.description == description))
        .collect();
    if passed.iter().any(|a| a.starts_on == date) {
        return Ok(Ok("unchanged"));
    }
    if !passed.is_empty() {
        return Ok(Err("masterdata.coursePassedAlready"));
    }
    if date > berlin_today().as_str() {
        return Ok(Err("masterdata.attendanceInFuture"));
    }
    let attendance_id = Uuid::now_v7();
    if !dry_run {
        sqlx::query(
            r#"insert into masterdata.course_attendance
                   (id, person_id, course_id, run_id, starts_on, ends_on, result, location, notes, description)
               values ($1, $2, $3, null, $4::date, null, 'passed', '', '', $5)"#,
        )
        .bind(attendance_id)
        .bind(person.id)
        .bind(course.id)
        .bind(date)
        .bind(&description)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
        history::record_created(
            tx,
            actor,
            ATTENDANCE_TABLE,
            attendance_id,
            Some(HistoryParent::new(PERSON_TABLE, person.id)),
            ATTENDANCE_RENAMES,
        )
        .await
        .map_err(internal)?;
    }
    attendances.push(AttendanceRec {
        person_id: person.id,
        course_id: course.id,
        starts_on: date.to_string(),
        description,
    });
    let valid: HashSet<String> = person.valid_qualifications(date).into_iter().map(str::to_string).collect();
    for key in course.grants.iter().filter(|q| !valid.contains(*q)) {
        let months = catalog.iter().find(|e| e.kind == "qualification" && &e.key == key).and_then(CatalogRec::validity_months);
        let until = valid_until.map(str::to_string).or_else(|| months.and_then(|m| add_months(date, m)));
        if !dry_run {
            insert_qualification(tx, actor, person.id, key, date, until.as_deref(), Some(&attendance_id.to_string())).await?;
        }
        person.qualifications.push(Qualification {
            qualification: key.clone(),
            acquired_on: date.to_string(),
            valid_until: until,
        });
    }
    Ok(Ok("create"))
}

async fn insert_qualification(
    tx: &mut PgConnection,
    actor: &HistoryActor,
    person_id: Uuid,
    qualification: &str,
    acquired_on: &str,
    valid_until: Option<&str>,
    attendance_id: Option<&str>,
) -> Result<(), ImportRunError> {
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into masterdata.person_qualification
               (id, person_id, qualification, acquired_on, valid_until, course_attendance_id, notes)
           values ($1, $2, $3, $4::date, $5::date, $6, '')"#,
    )
    .bind(id)
    .bind(person_id)
    .bind(qualification)
    .bind(acquired_on)
    .bind(valid_until)
    .bind(attendance_id)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    history::record_created(
        tx,
        actor,
        QUALIFICATION_TABLE,
        id,
        Some(HistoryParent::new(PERSON_TABLE, person_id)),
        QUALIFICATION_RENAMES,
    )
    .await
    .map_err(internal)?;
    Ok(())
}

async fn run_career(
    pool: &PgPool,
    rows: Vec<ImportRow>,
    input: ImportRunInput,
) -> Result<ImportRunResult, ImportRunError> {
    let dry_run = input.dry_run;
    let today = berlin_today();
    let create_entries = input.options.get("createCatalogEntries").copied().unwrap_or(false)
        && can_anywhere(&input.user, CATALOGS_MANAGE);
    let actor = HistoryActor::from(&input.user);
    let mut tx = pool.begin().await.map_err(internal)?;

    // Persons with their qualifications, ranks, honors and offices.
    let mut persons: Vec<PersonRec> = Vec::new();
    let mut index_by_id: HashMap<Uuid, usize> = HashMap::new();
    for r in sqlx::query(
        r#"select id, personnel_number, first_name, last_name, birth_date::text as birth_date, status
           from masterdata.person"#,
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?
    {
        let id: Uuid = r.get("id");
        index_by_id.insert(id, persons.len());
        persons.push(PersonRec {
            id,
            personnel_number: r.get("personnel_number"),
            first_name: r.get("first_name"),
            last_name: r.get("last_name"),
            birth_date: r.get("birth_date"),
            status: r.get("status"),
            memberships: vec![],
            qualifications: vec![],
            ranks: vec![],
            honors: vec![],
            offices: vec![],
        });
    }
    for r in sqlx::query(
        r#"select person_id, department_id, "from"::text as m_from, "to"::text as m_to from masterdata.membership"#,
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?
    {
        if let Some(&i) = index_by_id.get(&r.get::<Uuid, _>("person_id")) {
            persons[i]
                .memberships
                .push((r.get("department_id"), r.get("m_from"), r.get("m_to")));
        }
    }
    for r in sqlx::query(
        r#"select person_id, qualification, acquired_on::text as acquired_on, valid_until::text as valid_until
           from masterdata.person_qualification"#,
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?
    {
        if let Some(&i) = index_by_id.get(&r.get::<Uuid, _>("person_id")) {
            persons[i].qualifications.push(Qualification {
                qualification: r.get("qualification"),
                acquired_on: r.get("acquired_on"),
                valid_until: r.get("valid_until"),
            });
        }
    }
    for (sql, target) in [
        (r#"select person_id, rank as value, since::text as on_date from masterdata.rank_assignment"#, 0),
        (r#"select person_id, honor as value, awarded_on::text as on_date from masterdata.honor_award"#, 1),
        (r#"select person_id, office as value, "from"::text as on_date from masterdata.office_assignment"#, 2),
    ] {
        for r in sqlx::query(sql).fetch_all(&mut *tx).await.map_err(internal)? {
            if let Some(&i) = index_by_id.get(&r.get::<Uuid, _>("person_id")) {
                let entry = (r.get::<String, _>("value"), r.get::<String, _>("on_date"));
                match target {
                    0 => persons[i].ranks.push(entry),
                    1 => persons[i].honors.push(entry),
                    _ => persons[i].offices.push(entry),
                }
            }
        }
    }

    let departments: Vec<DepartmentRec> = sqlx::query(r#"select id, name, short_name from masterdata.department"#)
        .fetch_all(&mut *tx)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|r| DepartmentRec { id: r.get("id"), name: r.get("name"), short_name: r.get("short_name") })
        .collect();

    let mut catalog: Vec<CatalogRec> = sqlx::query(
        r#"select kind, key, name, attributes, active from masterdata.catalog_entry
           where kind = any($1) order by sort_order, key"#,
    )
    .bind(CAREER_KINDS.iter().map(|k| k.to_string()).collect::<Vec<_>>())
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?
    .into_iter()
    .map(|r| {
        let name: Value = r.get("name");
        let text = |lang: &str| name.get(lang).and_then(Value::as_str).unwrap_or("").to_string();
        CatalogRec::new(&r.get::<String, _>("kind"), &r.get::<String, _>("key"), &text("de"), &text("en"), r.get("attributes"), r.get("active"))
    })
    .collect();

    let courses: Vec<CourseRec> =
        sqlx::query(r#"select id, key, name, describe, grants_qualifications from masterdata.course where active"#)
            .fetch_all(&mut *tx)
            .await
            .map_err(internal)?
            .into_iter()
            .map(|r| {
                let name: Value = r.get("name");
                let text = |lang: &str| name.get(lang).and_then(Value::as_str).unwrap_or("").to_string();
                let grants: Value = r.get("grants_qualifications");
                let key: String = r.get("key");
                let (name_de, name_en) = (text("de"), text("en"));
                CourseRec {
                    id: r.get("id"),
                    names: [key.clone(), name_de.clone(), name_en.clone()].into_iter().filter(|n| !n.is_empty()).collect(),
                    key,
                    name_de,
                    name_en,
                    describe: r.get("describe"),
                    grants: grants
                        .as_array()
                        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                        .unwrap_or_default(),
                }
            })
            .collect();
    // Matched by name only without a qualification of that name; collective courses only through a mapping.
    let named_courses: Vec<usize> = (0..courses.len()).filter(|&i| !courses[i].describe).collect();

    let mut attendances: Vec<AttendanceRec> = sqlx::query(
        r#"select person_id, course_id, starts_on::text as starts_on, description
           from masterdata.course_attendance where result = 'passed'"#,
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?
    .into_iter()
    .map(|r| AttendanceRec {
        person_id: r.get("person_id"),
        course_id: r.get("course_id"),
        starts_on: r.get("starts_on"),
        description: r.get("description"),
    })
    .collect();

    let remembered = if let Some(r) = input.remembered.clone() {
        r
    } else {
        let mut remembered: HashMap<String, HashMap<String, String>> = HashMap::new();
        for r in sqlx::query(r#"select kind, normalized, key from core.import_mapping where kind = any($1)"#)
            .bind(CAREER_KINDS.iter().map(|k| k.to_string()).collect::<Vec<_>>())
            .fetch_all(&mut *tx)
            .await
            .map_err(internal)?
        {
            remembered.entry(r.get("kind")).or_default().insert(r.get("normalized"), r.get("key"));
        }
        remembered
    };
    let mut mappings = ValueMappings::new(input.mappings.clone(), remembered);

    let mut results: Vec<Value> = Vec::new();

    for ImportRow { row, values } in rows {
        let get = |k: &str| values.get(k).map(String::as_str).unwrap_or("");
        let mut messages: Vec<Value> = Vec::new();
        let label = [if !get("personName").is_empty() { get("personName") } else { get("personnelNumber") }, get("name")]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        macro_rules! fail {
            ($code:expr) => {{
                results.push(row_result(row, "error", &label, vec![json!({ "code": $code })]));
                continue;
            }};
            ($code:expr, $params:expr) => {{
                results.push(row_result(row, "error", &label, vec![message($code, $params)]));
                continue;
            }};
        }

        let Some(kind) = kind_of(get("kind")) else {
            fail!("masterdata.import.unknownCareerKind", json!({ "value": get("kind") }));
        };
        let date = parse_date(get("date")).filter(|d| is_real_date(d));
        let valid_until = if get("validUntil").is_empty() { None } else { parse_date(get("validUntil")).filter(|d| is_real_date(d)) };
        let Some(date) = date.filter(|_| get("validUntil").is_empty() || valid_until.is_some()) else {
            fail!("imports.invalidDate");
        };
        let birth_date = if get("birthDate").is_empty() { None } else { parse_date(get("birthDate")) };

        let matches: Vec<usize> = if !get("personnelNumber").is_empty() {
            (0..persons.len()).filter(|&i| persons[i].personnel_number.as_deref() == Some(get("personnelNumber"))).collect()
        } else {
            let wanted = name_key(get("personName"));
            (0..persons.len())
                .filter(|&i| {
                    let p = &persons[i];
                    name_key(&format!("{} {}", p.last_name, p.first_name)) == wanted
                        && match (&birth_date, &p.birth_date) {
                            (Some(b), Some(pb)) => b == pb,
                            _ => true,
                        }
                })
                .collect()
        };
        if matches.len() != 1 {
            fail!(
                if matches.is_empty() { "masterdata.import.unknownPerson" } else { "masterdata.import.ambiguous" },
                json!({ "name": if !get("personName").is_empty() { get("personName") } else { get("personnelNumber") } })
            );
        }
        let pi = matches[0];
        if !can_for_departments(&input.user, WRITE, &persons[pi].departments_of(&today)) {
            fail!("auth.forbidden");
        }

        let name = get("name").trim().to_string();
        let kind_name = kind.as_str();
        let active: Vec<usize> = (0..catalog.len()).filter(|&i| catalog[i].kind == kind_name && catalog[i].active).collect();
        // Names first (qualifications before courses), then the chosen or remembered mappings; the user is asked only
        // if neither matches. A mapping to `course:<key>` targets a course of the course catalog (any kind except ranks).
        let mut entry: Option<usize> = {
            let names: Vec<&[String]> = active.iter().map(|&i| catalog[i].names.as_slice()).collect();
            match_catalog(&names, &name).map(|p| active[p])
        };
        let mut course: Option<usize> = if entry.is_none() && kind == Kind::Qualification {
            let names: Vec<&[String]> = named_courses.iter().map(|&i| courses[i].names.as_slice()).collect();
            match_catalog(&names, &name).map(|p| named_courses[p])
        } else {
            None
        };
        if entry.is_none() && course.is_none() && !name.is_empty() {
            if let Some(key) = mappings.mapped(kind_name, &name) {
                if kind != Kind::Rank && key.starts_with(COURSE_TARGET_PREFIX) {
                    course = courses.iter().position(|c| format!("{COURSE_TARGET_PREFIX}{}", c.key) == key);
                } else {
                    entry = active.iter().copied().find(|&i| catalog[i].key == key);
                }
            }
        }
        if let Some(ci) = course {
            let outcome = attend(
                &mut tx,
                dry_run,
                &actor,
                &mut persons[pi],
                &courses[ci],
                &name,
                &date,
                valid_until.as_deref(),
                &catalog,
                &mut attendances,
            )
            .await?;
            match outcome {
                Ok(action) => results.push(row_result(row, action, &label, messages)),
                Err(code) => fail!(code),
            }
            continue;
        }
        if entry.is_none() && create_entries && !name.is_empty() {
            let key = new_key(&name, |key| catalog.iter().any(|e| e.kind == kind_name && e.key == key));
            let attributes = match kind {
                Kind::Rank => json!({ "abbreviation": "", "level": 0 }),
                Kind::Qualification => json!({ "validityMonths": null }),
                _ => json!({}),
            };
            if !dry_run {
                let catalog_id = Uuid::now_v7();
                sqlx::query(
                    r#"insert into masterdata.catalog_entry (id, kind, key, name, sort_order, active, attributes, version)
                       values ($1, $2, $3, $4::jsonb, 1000, true, $5::jsonb, 1)"#,
                )
                .bind(catalog_id)
                .bind(kind_name)
                .bind(&key)
                .bind(json!({ "de": name, "en": name }).to_string())
                .bind(attributes.to_string())
                .execute(&mut *tx)
                .await
                .map_err(internal)?;
                history::record_created(&mut *tx, &actor, CATALOG_TABLE, catalog_id, None, &[])
                    .await
                    .map_err(internal)?;
            }
            catalog.push(CatalogRec::new(kind_name, &key, &name, &name, attributes, true));
            entry = Some(catalog.len() - 1);
            messages.push(message("masterdata.import.catalogEntryCreated", json!({ "name": name })));
        }
        let Some(ei) = entry else {
            if !name.is_empty() {
                mappings.unmatch(kind_name, &name);
            }
            fail!("masterdata.import.unknownCatalogEntry", json!({ "kind": kind_name, "value": name, "name": name }));
        };
        let key = catalog[ei].key.clone();
        let person_id = persons[pi].id;

        let exists = match kind {
            Kind::Qualification => {
                let exists = persons[pi].qualifications.iter().any(|q| q.qualification == key && q.acquired_on == date);
                if !exists {
                    let until = valid_until.clone().or_else(|| catalog[ei].validity_months().and_then(|m| add_months(&date, m)));
                    if !dry_run {
                        insert_qualification(&mut tx, &actor, person_id, &key, &date, until.as_deref(), None).await?;
                    }
                    persons[pi].qualifications.push(Qualification { qualification: key, acquired_on: date, valid_until: until });
                }
                exists
            }
            Kind::Rank => {
                let exists = persons[pi].ranks.iter().any(|(r, since)| *r == key && *since == date);
                if !exists {
                    if !dry_run {
                        let id = Uuid::now_v7();
                        sqlx::query(
                            r#"insert into masterdata.rank_assignment (id, person_id, rank, since, notes)
                               values ($1, $2, $3, $4::date, '')"#,
                        )
                        .bind(id)
                        .bind(person_id)
                        .bind(&key)
                        .bind(&date)
                        .execute(&mut *tx)
                        .await
                        .map_err(internal)?;
                        history::record_created(
                            &mut *tx,
                            &actor,
                            RANK_TABLE,
                            id,
                            Some(HistoryParent::new(PERSON_TABLE, person_id)),
                            RANK_RENAMES,
                        )
                        .await
                        .map_err(internal)?;
                    }
                    persons[pi].ranks.push((key, date));
                }
                exists
            }
            Kind::Honor => {
                let exists = persons[pi].honors.iter().any(|(h, on)| *h == key && *on == date);
                if !exists {
                    if !dry_run {
                        let id = Uuid::now_v7();
                        sqlx::query(
                            r#"insert into masterdata.honor_award (id, person_id, honor, awarded_on, notes)
                               values ($1, $2, $3, $4::date, '')"#,
                        )
                        .bind(id)
                        .bind(person_id)
                        .bind(&key)
                        .bind(&date)
                        .execute(&mut *tx)
                        .await
                        .map_err(internal)?;
                        history::record_created(
                            &mut *tx,
                            &actor,
                            HONOR_TABLE,
                            id,
                            Some(HistoryParent::new(PERSON_TABLE, person_id)),
                            HONOR_RENAMES,
                        )
                        .await
                        .map_err(internal)?;
                    }
                    persons[pi].honors.push((key, date));
                }
                exists
            }
            Kind::Office => {
                let brigade = matches!(get("brigadeOffice").to_lowercase().as_str(), "ja" | "yes" | "1");
                let department_name = get("department").trim();
                let department = if brigade || department_name.is_empty() { None } else { department_id(&departments, department_name) };
                if !brigade && !department_name.is_empty() && department.is_none() {
                    mappings.unmatch("department", department_name);
                    fail!("masterdata.import.unknownDepartment", json!({ "name": department_name }));
                }
                let exists = persons[pi].offices.iter().any(|(o, from)| *o == key && *from == date);
                if !exists {
                    if !dry_run {
                        let id = Uuid::now_v7();
                        sqlx::query(
                            r#"insert into masterdata.office_assignment (id, person_id, office, department_id, "from", "to", notes)
                               values ($1, $2, $3, $4, $5::date, $6::date, '')"#,
                        )
                        .bind(id)
                        .bind(person_id)
                        .bind(&key)
                        .bind(department.map(|d| d.to_string()))
                        .bind(&date)
                        .bind(&valid_until)
                        .execute(&mut *tx)
                        .await
                        .map_err(internal)?;
                        history::record_created(
                            &mut *tx,
                            &actor,
                            OFFICE_TABLE,
                            id,
                            Some(HistoryParent::new(PERSON_TABLE, person_id)),
                            OFFICE_RENAMES,
                        )
                        .await
                        .map_err(internal)?;
                    }
                    persons[pi].offices.push((key, date));
                }
                exists
            }
        };
        results.push(row_result(row, if exists { "unchanged" } else { "create" }, &label, messages));
    }

    // A dry run writes nothing; the transaction is only a consistent read.
    tx.commit().await.map_err(internal)?;
    let mut result = ImportRunResult::from_row_actions(dry_run, results);
    let (unmatched, used) = mappings.into_unmatched_and_used();
    result.unmatched = unmatched;
    result.used = used;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn matches_catalog_names() {
        let a = names(&["squad-leader", "Truppführer", "Squad leader"]);
        let b = names(&["group-leader", "Gruppenführer", "Group leader"]);
        let entries: Vec<&[String]> = vec![&a, &b];
        assert_eq!(match_catalog(&entries, "Truppführer, Lehrgang auf Kreisebene"), Some(0));
        assert_eq!(match_catalog(&entries, "Gruppenführer/-in"), Some(1));
        assert_eq!(match_catalog(&entries, "Unbekannt"), None);
        assert_eq!(match_catalog(&entries, "in der"), None);
    }

    #[test]
    fn deputy_qualifier_matches_deputy_entries() {
        let entries = template_names("office");
        let refs: Vec<&[String]> = entries.iter().map(|(_, n)| n.as_slice()).collect();
        let key = |t: &str| match_catalog(&refs, t).map(|i| entries[i].0.clone());
        assert_eq!(key("Stellv. Abteilungskommandant").as_deref(), Some("deputy-department-commander"));
        assert_eq!(key("2. Stellv. Abteilungskommandant").as_deref(), Some("deputy-department-commander"));
        assert_eq!(key("1. Stellv. Kommandant").as_deref(), Some("deputy-commander"));
        assert_eq!(key("2. Stellv. Kommandant").as_deref(), Some("deputy-commander"));
        assert_eq!(key("Stellvertretender Kommandant").as_deref(), Some("deputy-commander"));
        assert_eq!(key("Abteilungskommandant").as_deref(), Some("department-commander"));
        assert_eq!(key("Stellv. Atemschutzgerätewart"), None);
        assert!(key("Atemschutzgerätewart").is_some());
    }

    #[test]
    fn deputy_qualifier_matches_custom_deputy_entries() {
        let head = names(&["command-group-leader", "Führungsgruppenleiter"]);
        let deputy = names(&["deputy-command-group-leader", "Stellv. Führungsgruppenleiter"]);
        let entries: Vec<&[String]> = vec![&head, &deputy];
        assert_eq!(match_catalog(&entries, "Stellv. Führungsgruppenleiter"), Some(1));
        assert_eq!(match_catalog(&entries, "Stv. Führungsgruppenleiter"), Some(1));
        assert_eq!(match_catalog(&entries, "1. Stellv. Führungsgruppenleiter"), Some(1));
        assert_eq!(match_catalog(&entries, "Führungsgruppenleiter"), Some(0));
        // Without a deputy entry the deputy never becomes the head office.
        let only_head: Vec<&[String]> = vec![&head];
        assert_eq!(match_catalog(&only_head, "Stellv. Führungsgruppenleiter"), None);
    }

    #[test]
    fn most_specific_contained_entry_wins() {
        let a = names(&["Feuerwehr-Ehrenzeichen BW in Silber (25 Jahre)"]);
        let b = names(&["Feuerwehr-Ehrenzeichen"]);
        let entries: Vec<&[String]> = vec![&a, &b];
        assert_eq!(match_catalog(&entries, "Feuerwehr-Ehrenzeichen in Silber"), Some(0));
    }

    #[test]
    fn strips_gender_forms_and_brackets() {
        assert_eq!(without_gender_forms("gruppenführer/-in x"), "gruppenführer x");
        assert_eq!(without_gender_forms("kamerad/-frau"), "kamerad");
        assert_eq!(without_gender_forms("a/inn"), "a/inn");
        assert_eq!(without_brackets("a (b) c (d"), "a   c (d");
    }

    #[test]
    fn builds_keys_and_kinds() {
        assert_eq!(new_key("Motorsägen-Grundlehrgang", |_| false), "motorsaegen-grundlehrgang");
        assert_eq!(new_key("###", |_| false), "entry");
        assert_eq!(new_key("Test", |k| k == "test"), "test-2");
        assert!(kind_of("Lehrgang") == Some(Kind::Qualification));
        assert!(kind_of("Beförderung (Dienstgrad)") == Some(Kind::Rank));
        assert!(kind_of("Ehrung") == Some(Kind::Honor));
        assert!(kind_of("Funktion") == Some(Kind::Office));
        assert!(kind_of("x").is_none());
        assert_eq!(name_key("Müller, Anna"), name_key("Anna Müller"));
    }

    #[test]
    fn adds_months_clamped() {
        assert_eq!(add_months("2026-01-31", 1).as_deref(), Some("2026-02-28"));
        assert_eq!(add_months("2026-11-15", 3).as_deref(), Some("2027-02-15"));
    }

    /// Names of the BW template entries of a kind, like the import builds them (key, German and English name, abbreviation).
    fn template_names(kind: &str) -> Vec<(String, Vec<String>)> {
        let template: Vec<Value> = serde_json::from_str(include_str!("bw_catalog_template.json")).unwrap();
        template
            .iter()
            .filter(|e| e["kind"] == kind)
            .map(|e| {
                let key = e["key"].as_str().unwrap().to_string();
                let names: Vec<String> = [
                    e["key"].as_str().unwrap_or(""),
                    e["name"]["de"].as_str().unwrap_or(""),
                    e["name"]["en"].as_str().unwrap_or(""),
                    e["attributes"]["abbreviation"].as_str().unwrap_or(""),
                ]
                .into_iter()
                .map(str::to_string)
                .collect();
                let names = names.into_iter().filter(|n| !n.is_empty()).collect();
                (key, names)
            })
            .collect()
    }

    fn key_of(kind: &str, text: &str) -> Option<String> {
        let entries = template_names(kind);
        let refs: Vec<&[String]> = entries.iter().map(|(_, n)| n.as_slice()).collect();
        match_catalog(&refs, text).map(|i| entries[i].0.clone())
    }

    #[test]
    fn matches_ranks_without_gender_forms() {
        assert_eq!(key_of("rank", "Feuerwehrmann").as_deref(), Some("fm"));
        assert_eq!(key_of("rank", "Oberlöschmeister").as_deref(), Some("olm"));
        assert_eq!(key_of("rank", "HBM").as_deref(), Some("hbm"));
    }

    #[test]
    fn matches_course_names_of_mp_feuer() {
        assert_eq!(key_of("qualification", "Truppführer, Lehrgang auf Kreisebene").as_deref(), Some("squad-leader"));
        assert_eq!(key_of("qualification", "Atemschutzgeräteträger, Lehrgang auf Kre").as_deref(), Some("breathing-apparatus"));
        assert_eq!(key_of("qualification", "Maschinist, Lehrgang auf Kreisebene").as_deref(), Some("machinist"));
        assert_eq!(key_of("qualification", "Gruppenführer").as_deref(), Some("group-leader"));
    }

    #[test]
    fn matches_honors_by_their_words() {
        assert_eq!(key_of("honor", "Feuerwehr-Ehrenzeichen in Silber").as_deref(), Some("state-honor-silver"));
        assert_eq!(key_of("honor", "Feuerwehr-Ehrenzeichen in Gold").as_deref(), Some("state-honor-gold"));
    }

    #[test]
    fn leaves_ambiguous_and_unknown_names_open() {
        assert_eq!(key_of("qualification", "Truppmann, Lehrgang auf Kreisebene"), None);
        assert_eq!(key_of("qualification", "Motorsägen-Grundlehrgang"), None);
        assert_eq!(key_of("rank", ""), None);
    }
}

