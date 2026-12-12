//! Nest masterdata + driver-license ListRegistry templates.

use std::collections::{HashMap, HashSet};

use forga_core::access_log;
use forga_core::lists::{
    list_column, list_param, list_param_select, list_purpose, list_title, meta_from_catalog,
    register_list, ListData, ListParamDef,
};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use forga_core::access::Grant;

use crate::common::{membership_rules, Scope};
use crate::courses::OPEN_NOMINATION;
use crate::driver_licenses::{check_tuple, license_status, load_checks, settings, valid_qualifications};
use crate::persons_write::{disabled_fields, read_driver_license};

const READ: &str = "masterdata.persons.read";
const CONTACT: &str = "masterdata.lists.contact";
const SENSITIVE: &str = "masterdata.persons.sensitive";
const PLAN: &str = "masterdata.courses.plan";
const LICENSE: &str = "masterdata.licenses.check";
/// Nest `LISTS_ACCESS_AREA` — read log for lists with contact or sensitive data (L15).
const LISTS_ACCESS_AREA: &str = "masterdata.lists";
/// Nest `filtered`: default status is all except `left`.
const ALL_EXCEPT_LEFT: &[&str] = &["probation", "active", "passive", "youth", "veterans"];

async fn log_list_access(
    auth: &forga_core::auth::AuthState,
    user: &forga_core::auth::AuthedUser,
    person_ids: &[String],
) {
    let refs: Vec<Option<&str>> = person_ids.iter().map(|id| Some(id.as_str())).collect();
    access_log::record(&auth.db.pool, user, &refs, LISTS_ACCESS_AREA).await;
}

fn department_param() -> ListParamDef {
    list_param("departmentId", "Abteilung", "Department", "department")
}

fn status_param() -> ListParamDef {
    list_param_select(
        "status",
        "Status",
        "Status",
        &[
            ("probation", "Probezeit", "Probation"),
            ("active", "Aktiv", "Active"),
            ("passive", "Passiv", "Passive"),
            ("youth", "Jugend", "Youth"),
            ("veterans", "Altersabteilung", "Veterans"),
            ("left", "Ausgeschieden", "Left"),
        ],
    )
}

fn period_params() -> Vec<ListParamDef> {
    vec![
        list_param("from", "Von", "From", "date"),
        list_param("to", "Bis", "To", "date"),
        department_param(),
    ]
}

fn berlin_today() -> String {
    chrono::Utc::now()
        .with_timezone(&chrono_tz::Europe::Berlin)
        .format("%Y-%m-%d")
        .to_string()
}

fn this_year() -> i32 {
    berlin_today()[..4].parse().unwrap_or(2026)
}

fn status_label(status: &str, language: &str) -> String {
    let (de, en) = match status {
        "probation" => ("Probezeit", "Probation"),
        "active" => ("Aktiv", "Active"),
        "passive" => ("Passiv", "Passive"),
        "youth" => ("Jugend", "Youth"),
        "veterans" => ("Altersabteilung", "Veterans"),
        "left" => ("Ausgeschieden", "Left"),
        other => return other.to_string(),
    };
    if language == "en" { en } else { de }.into()
}

fn license_state_label(state: &str, language: &str) -> String {
    let (de, en) = match state {
        "classes-missing" => ("Klassen fehlen", "Classes missing"),
        "overdue" => ("überfällig", "overdue"),
        "requested" => ("Vorlage angefordert", "Presentation requested"),
        "first-check-missing" => ("Ersterfassung fehlt", "First check missing"),
        "due" => ("fällig", "due"),
        "checked" => ("kontrolliert", "checked"),
        other => return other.to_string(),
    };
    if language == "en" { en } else { de }.into()
}

fn method_label(method: &str, language: &str) -> String {
    let (de, en) = match method {
        "in-person" => ("Original vorgelegt", "Original presented"),
        "transponder" => ("Selbstkontrolle Transponder", "Self-check transponder"),
        "barcode" => ("Selbstkontrolle Barcode", "Self-check barcode"),
        "legacy" => ("aus Altdaten", "from old data"),
        other => return other.to_string(),
    };
    if language == "en" { en } else { de }.into()
}

async fn departments(auth: &forga_core::auth::AuthState) -> forga_core::error::ApiResult<HashMap<String, String>> {
    Ok(sqlx::query(r#"select id::text as id, name from masterdata.department"#)
        .fetch_all(&auth.db.pool)
        .await?
        .into_iter()
        .map(|r| (r.get("id"), r.get("name")))
        .collect())
}

/// Nest `labels().entry(kind, key)` — localized catalog name, else the key.
async fn catalog_labels(
    auth: &forga_core::auth::AuthState,
    kind: &str,
    language: &str,
) -> forga_core::error::ApiResult<HashMap<String, String>> {
    Ok(sqlx::query(
        r#"select key, name from masterdata.catalog_entry where kind = $1"#,
    )
    .bind(kind)
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .map(|r| {
        let key: String = r.get("key");
        let name: Value = r.get("name");
        let label = name
            .get(language)
            .or_else(|| name.get("de"))
            .and_then(Value::as_str)
            .unwrap_or(&key)
            .to_string();
        (key, label)
    })
    .collect())
}

fn catalog_entry(labels: &HashMap<String, String>, key: Option<&str>) -> String {
    match key {
        Some(k) => labels.get(k).cloned().unwrap_or_else(|| k.to_string()),
        None => String::new(),
    }
}

/// Nest `courseLabel(name, description)`.
fn course_label(name: &str, description: &str) -> String {
    if description.is_empty() {
        name.to_string()
    } else {
        format!("{name}: {description}")
    }
}

fn priority_label(priority: i32, language: &str) -> String {
    let (de, en) = match priority {
        1 => ("hoch", "high"),
        2 => ("mittel", "medium"),
        3 => ("niedrig", "low"),
        _ => return priority.to_string(),
    };
    if language == "en" { en } else { de }.into()
}

fn nomination_status_label(status: &str, language: &str) -> String {
    let (de, en) = match status {
        "nominated" => ("vorgemerkt", "nominated"),
        "registered" => ("angemeldet", "registered"),
        "confirmed" => ("Platz zugesagt", "place confirmed"),
        other => return other.to_string(),
    };
    if language == "en" { en } else { de }.into()
}

fn attendance_result_label(result: &str, language: &str) -> String {
    let passed = result == "passed";
    if language == "en" {
        if passed { "passed" } else { "failed" }
    } else if passed {
        "bestanden"
    } else {
        "nicht bestanden"
    }
    .into()
}

/// Drop columns whose keys are in `disabled` (Nest L10 person-field switch-off).
fn columns_without_disabled(columns: &Value, disabled: &HashSet<String>) -> Value {
    match columns {
        Value::Array(arr) => Value::Array(
            arr.iter()
                .filter(|c| {
                    c.get("key")
                        .and_then(Value::as_str)
                        .map(|k| !disabled.contains(k))
                        .unwrap_or(true)
                })
                .cloned()
                .collect(),
        ),
        other => other.clone(),
    }
}

fn employer_name(employer: Option<Value>) -> String {
    employer
        .as_ref()
        .and_then(|v| v.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Nest `filtered(user, permission, filter)` → `findVisible` + optional department.
/// Applies department grant coverage (incl. sub-departments) and excludes Art. 18 restricted persons.
async fn load_persons(
    auth: &forga_core::auth::AuthState,
    user: &forga_core::auth::AuthedUser,
    permission: &str,
    department_id: Option<&str>,
    status: Option<&str>,
    statuses: &[&str],
) -> forga_core::error::ApiResult<Vec<sqlx::postgres::PgRow>> {
    let scope = Scope::load(&auth.db.pool, user).await?;
    let covered = match scope.grant(permission) {
        None => return Ok(Vec::new()),
        Some(Grant::Brigade) => None,
        Some(Grant::Departments(_)) => {
            let ids = scope.covered_departments(permission).unwrap_or_default();
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            Some(ids)
        }
    };
    let status_filter: Vec<String> = status
        .map(|s| vec![s.to_string()])
        .unwrap_or_else(|| {
            let list = if statuses.is_empty() {
                ALL_EXCEPT_LEFT
            } else {
                statuses
            };
            list.iter().map(|s| (*s).to_string()).collect()
        });
    // Nest visibleWhere: current membership in grant, or left with any past membership in grant.
    // Art. 18 `notRestricted` only while privacy is active (Nest ProcessingRestrictions.active).
    let not_restricted = forga_core::privacy::not_restricted_sql(&auth.db.pool, "p.id::text").await;
    let sql = if covered.is_some() {
        format!(
            r#"select p.id::text as id, p.last_name, p.first_name, p.status, p.personnel_number,
                  p.birth_date::text as birth_date, p.street, p.postal_code, p.city,
                  p.phone_mobile, p.phone_private, p.phone_work, p.email, p.employer,
                  p.joined_on::text as joined_on, p.probation_ends_on::text as probation_ends_on,
                  p.gender, p.driver_license,
                  (select m.department_id::text from masterdata.membership m
                     where m.person_id = p.id and (m."to" is null or m."to" >= current_date)
                     order by m."primary" desc, m."from" desc limit 1) as department_id,
                  (select r.rank from masterdata.rank_assignment r
                     where r.person_id = p.id order by r.since desc limit 1) as rank
           from masterdata.person p
           where p.anonymized_at is null
             and p.status = any($1)
             {not_restricted}
             and (
               exists (
                 select 1 from masterdata.membership m
                 where m.person_id = p.id
                   and m.department_id::text = any($3)
                   and m."from" <= current_date
                   and (m."to" is null or m."to" >= current_date)
               )
               or (
                 p.status = 'left'
                 and exists (
                   select 1 from masterdata.membership m
                   where m.person_id = p.id and m.department_id::text = any($3)
                 )
               )
             )
             and ($2::text is null or exists (
                   select 1 from masterdata.membership m
                   where m.person_id = p.id
                     and m.department_id::text = $2
                     and (m."to" is null or m."to" >= current_date)))
           order by p.last_name, p.first_name"#
        )
    } else {
        format!(
            r#"select p.id::text as id, p.last_name, p.first_name, p.status, p.personnel_number,
                  p.birth_date::text as birth_date, p.street, p.postal_code, p.city,
                  p.phone_mobile, p.phone_private, p.phone_work, p.email, p.employer,
                  p.joined_on::text as joined_on, p.probation_ends_on::text as probation_ends_on,
                  p.gender, p.driver_license,
                  (select m.department_id::text from masterdata.membership m
                     where m.person_id = p.id and (m."to" is null or m."to" >= current_date)
                     order by m."primary" desc, m."from" desc limit 1) as department_id,
                  (select r.rank from masterdata.rank_assignment r
                     where r.person_id = p.id order by r.since desc limit 1) as rank
           from masterdata.person p
           where p.anonymized_at is null
             and p.status = any($1)
             {not_restricted}
             and ($2::text is null or exists (
                   select 1 from masterdata.membership m
                   where m.person_id = p.id
                     and m.department_id::text = $2
                     and (m."to" is null or m."to" >= current_date)))
           order by p.last_name, p.first_name"#
        )
    };
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(&status_filter).bind(department_id);
    if let Some(depts) = covered.as_ref() {
        q = q.bind(depts);
    }
    q.fetch_all(&auth.db.pool).await.map_err(Into::into)
}

/// Visible person IDs for a permission (Nest `findVisible` id set), for filtering non-person queries.
async fn visible_person_ids(
    auth: &forga_core::auth::AuthState,
    user: &forga_core::auth::AuthedUser,
    permission: &str,
) -> forga_core::error::ApiResult<HashSet<String>> {
    let rows = load_persons(auth, user, permission, None, None, ALL_EXCEPT_LEFT).await?;
    Ok(rows.into_iter().map(|r| r.get("id")).collect())
}

/// Registers masterdata list templates (persons + licenses).
pub fn register_lists() {
    access_log::register_area(
        "masterdata.person-sensitive",
        "Personalakte mit sensiblen Feldern",
        "Person file with sensitive fields",
    );
    access_log::register_area(
        LISTS_ACCESS_AREA,
        "Listen mit Kontakt- oder sensiblen Daten",
        "Lists with contact or sensitive data",
    );
    register_members();
    register_signatures();
    register_phones();
    register_complete();
    register_birthdays();
    register_jubilees();
    register_qualification_matrix();
    register_breathing_apparatus();
    register_probation();
    register_age_limits();
    register_strength();
    register_vehicles();
    register_course_nominations();
    register_course_year();
    register_driver_licenses();
    register_driver_license_checks();
}

fn register_members() {
    let meta = meta_from_catalog("masterdata.members", READ, true)
        .expect("catalog")
        .with_personal_data_kind("contact")
        .with_orientation("landscape")
        .with_parameters(vec![department_param(), status_param()])
        .with_purposes(vec![
            list_purpose(
                "overview",
                "Übersicht der Mitglieder (ohne Kontaktdaten)",
                "Overview of the members (without contact details)",
                Some(&["name", "department", "rank", "status", "joinedOn"]),
                None,
            ),
            list_purpose(
                "contact",
                "Kontaktaufnahme (mit Handynummer und E-Mail)",
                "Contacting (with mobile number and e-mail)",
                None,
                Some(CONTACT),
            ),
        ]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
        list_column("rank", "Dienstgrad", "Rank", Some(1.5), None),
        list_column("status", "Status", "Status", None, None),
        list_column("joinedOn", "Eintritt", "Joined", None, None),
        list_column("phoneMobile", "Mobil", "Mobile", Some(1.2), None),
        list_column("email", "E-Mail", "E-mail", Some(2.0), None),
    ]);
    register_list(meta, move |auth, user, params, language, purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let status = params.get("status").and_then(Value::as_str);
            let rows_db = load_persons(&auth, &user, READ, department_id, status, ALL_EXCEPT_LEFT).await?;
            let departments = departments(&auth).await?;
            let ranks = catalog_labels(&auth, "rank", &language).await?;
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = rows_db
                .into_iter()
                .map(|r| {
                    let id: String = r.get("id");
                    person_ids.push(id);
                    let dept = r.get::<Option<String>, _>("department_id").unwrap_or_default();
                    let st: String = r.get("status");
                    let rank = r.get::<Option<String>, _>("rank");
                    json!({
                        "name": format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                        "department": departments.get(&dept).cloned().unwrap_or_default(),
                        "rank": catalog_entry(&ranks, rank.as_deref()),
                        "status": status_label(&st, &language),
                        "joinedOn": r.get::<Option<String>, _>("joined_on"),
                        "phoneMobile": r.get::<Option<String>, _>("phone_mobile").unwrap_or_default(),
                        "email": r.get::<Option<String>, _>("email").unwrap_or_default(),
                    })
                })
                .collect();
            // Nest: without contact details the list holds no data for the read log.
            if purpose.as_deref() != Some("overview") {
                log_list_access(&auth, &user, &person_ids).await;
            }
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: None,
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_signatures() {
    let meta = meta_from_catalog("masterdata.signatures", READ, true)
        .expect("catalog")
        .with_signature_column()
        .with_parameters(vec![
            department_param(),
            status_param(),
            list_param("title", "Anlass", "Occasion", "text"),
            list_param("date", "Datum", "Date", "date"),
        ]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("number", "Nr.", "No.", Some(0.4), Some("right")),
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let status = params.get("status").and_then(Value::as_str);
            let rows_db = load_persons(&auth, &user, READ, department_id, status, ALL_EXCEPT_LEFT).await?;
            let departments = departments(&auth).await?;
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = rows_db
                .into_iter()
                .enumerate()
                .map(|(i, r)| {
                    let id: String = r.get("id");
                    person_ids.push(id);
                    let dept = r.get::<Option<String>, _>("department_id").unwrap_or_default();
                    json!({
                        "number": i + 1,
                        "name": format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                        "department": departments.get(&dept).cloned().unwrap_or_default(),
                    })
                })
                .collect();
            let title = params.get("title").and_then(Value::as_str).unwrap_or("");
            let date = params
                .get("date")
                .and_then(Value::as_str)
                .map(|d| {
                    if language == "de" && d.len() == 10 {
                        format!("{}.{}.{}", &d[8..10], &d[5..7], &d[0..4])
                    } else {
                        d.to_string()
                    }
                })
                .unwrap_or_default();
            let subtitle = [title, date.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" – ");
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: if subtitle.is_empty() { None } else { Some(subtitle) },
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_phones() {
    let meta = meta_from_catalog("masterdata.phones", CONTACT, true)
        .expect("catalog")
        .with_personal_data_kind("contact")
        .with_parameters(vec![department_param()])
        .with_purposes(vec![
            list_purpose(
                "department",
                "Telefonliste der Abteilung (Handynummer nur mit Einwilligung)",
                "Phone list of the department (mobile number only with consent)",
                None,
                None,
            ),
            list_purpose(
                "leaders",
                "Führungskräfte (Alarmierung, Erreichbarkeit)",
                "Leaders (alerting, reachability)",
                None,
                None,
            ),
        ]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
        list_column("phoneMobile", "Mobil", "Mobile", Some(1.3), None),
        list_column("phonePrivate", "Privat", "Private", Some(1.3), None),
        list_column("phoneWork", "Dienstlich", "Work", Some(1.3), None),
    ]);
    register_list(meta, move |auth, user, params, language, purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let leaders = purpose.as_deref() == Some("leaders");
            let mut rows_db = load_persons(&auth, &user, READ, department_id, None, ALL_EXCEPT_LEFT).await?;
            if leaders {
                let today = berlin_today();
                let leader_quals = ["group-leader", "platoon-leader", "unit-leader"];
                let leader_ids: HashSet<String> = sqlx::query_scalar(
                    r#"select distinct person_id::text from masterdata.person_qualification
                       where qualification = any($1) and (valid_until is null or valid_until::text >= $2)
                       union
                       select distinct person_id::text from masterdata.office_assignment
                       where "from"::text <= $2 and ("to" is null or "to"::text >= $2)"#,
                )
                .bind(&leader_quals[..])
                .bind(&today)
                .fetch_all(&auth.db.pool)
                .await?
                .into_iter()
                .collect();
                rows_db.retain(|r| leader_ids.contains(&r.get::<String, _>("id")));
            }
            let departments = departments(&auth).await?;
            let disabled = disabled_fields(&auth).await?;
            let via = if language == "en" {
                "via group leader"
            } else {
                "über Gruppenführer"
            };
            // Nest `CONSENTS.withEffect('masterdata.phone-list-mobile')`: catalog keys whose effects include it.
            // Without the privacy module there is no consent management: lists behave as without consents.
            let privacy_off = forga_core::modules_api::inactive_ids(&auth.db.pool).await?.contains("privacy");
            let consented: Option<HashSet<String>> = if leaders || privacy_off {
                None
            } else {
                let ids: Vec<String> = rows_db.iter().map(|r| r.get("id")).collect();
                Some(
                    sqlx::query_scalar(
                        r#"select distinct c.person_id
                           from privacy.consent c
                           where c.person_id = any($1)
                             and c.withdrawn_on is null and c.superseded_on is null
                             and c.key in (
                               select elem->>'key'
                               from core.setting s,
                                    lateral jsonb_array_elements(coalesce(s.value->'consents', s.value)) elem
                               where s.section = 'privacy.consents'
                                 and elem->'effects' ? 'masterdata.phone-list-mobile'
                             )"#,
                    )
                    .bind(&ids)
                    .fetch_all(&auth.db.pool)
                    .await
                    .unwrap_or_else(|_| ids.clone())
                    .into_iter()
                    .collect(),
                )
            };
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = rows_db
                .into_iter()
                .map(|r| {
                    let id: String = r.get("id");
                    person_ids.push(id.clone());
                    let dept = r.get::<Option<String>, _>("department_id").unwrap_or_default();
                    let mobile = r.get::<Option<String>, _>("phone_mobile").unwrap_or_default();
                    let phone_mobile = if consented.as_ref().is_none_or(|c| c.contains(&id)) {
                        mobile
                    } else if mobile.is_empty() {
                        String::new()
                    } else {
                        via.to_string()
                    };
                    json!({
                        "name": format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                        "department": departments.get(&dept).cloned().unwrap_or_default(),
                        "phoneMobile": phone_mobile,
                        "phonePrivate": r.get::<Option<String>, _>("phone_private").unwrap_or_default(),
                        "phoneWork": r.get::<Option<String>, _>("phone_work").unwrap_or_default(),
                    })
                })
                .collect();
            log_list_access(&auth, &user, &person_ids).await;
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: if leaders {
                    Some(if language == "en" {
                        "Leaders".into()
                    } else {
                        "Führungskräfte".into()
                    })
                } else {
                    None
                },
                // Nest L10: switched-off person fields are not listed.
                columns: columns_without_disabled(&columns, &disabled),
                rows: Value::Array(rows),
                personal_data: true,
                purpose,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_complete() {
    let meta = meta_from_catalog("masterdata.complete", SENSITIVE, true)
        .expect("catalog")
        .with_orientation("landscape")
        .with_personal_data_kind("sensitive")
        .with_parameters(vec![department_param(), status_param()])
        .with_purposes(vec![
            list_purpose(
                "administration",
                "Personalverwaltung (alle Spalten)",
                "Personnel administration (all columns)",
                None,
                None,
            ),
            list_purpose(
                "addresses",
                "Anschriftenliste (z. B. Einladungen)",
                "Address list (e.g. invitations)",
                Some(&["name", "address", "department"]),
                None,
            ),
        ]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("personnelNumber", "Pers.-Nr.", "No.", Some(0.7), None),
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("birthDate", "Geburtsdatum", "Date of birth", None, None),
        list_column("address", "Anschrift", "Address", Some(2.5), None),
        list_column("phoneMobile", "Mobil", "Mobile", Some(1.2), None),
        list_column("email", "E-Mail", "E-mail", Some(1.8), None),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
        list_column("rank", "Dienstgrad", "Rank", Some(1.2), None),
        list_column("joinedOn", "Eintritt", "Joined", None, None),
        list_column("employer", "Arbeitgeber", "Employer", Some(1.5), None),
    ]);
    register_list(meta, move |auth, user, params, language, purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let status = params.get("status").and_then(Value::as_str);
            let rows_db =
                load_persons(&auth, &user, SENSITIVE, department_id, status, ALL_EXCEPT_LEFT).await?;
            let departments = departments(&auth).await?;
            let ranks = catalog_labels(&auth, "rank", &language).await?;
            let disabled = disabled_fields(&auth).await?;
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = rows_db
                .into_iter()
                .map(|r| {
                    let id: String = r.get("id");
                    person_ids.push(id);
                    let dept = r.get::<Option<String>, _>("department_id").unwrap_or_default();
                    let street: Option<String> = r.get("street");
                    let postal: Option<String> = r.get("postal_code");
                    let city: Option<String> = r.get("city");
                    let address = [
                        street.unwrap_or_default(),
                        format!("{} {}", postal.unwrap_or_default(), city.unwrap_or_default())
                            .trim()
                            .to_string(),
                    ]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ");
                    let rank = r.get::<Option<String>, _>("rank");
                    let employer: Option<Value> = r.get("employer");
                    json!({
                        "personnelNumber": r.get::<Option<String>, _>("personnel_number"),
                        "name": format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                        "birthDate": r.get::<Option<String>, _>("birth_date"),
                        "address": address,
                        "phoneMobile": r.get::<Option<String>, _>("phone_mobile").unwrap_or_default(),
                        "email": r.get::<Option<String>, _>("email").unwrap_or_default(),
                        "department": departments.get(&dept).cloned().unwrap_or_default(),
                        "rank": catalog_entry(&ranks, rank.as_deref()),
                        "joinedOn": r.get::<Option<String>, _>("joined_on"),
                        "employer": employer_name(employer),
                    })
                })
                .collect();
            log_list_access(&auth, &user, &person_ids).await;
            // Nest L10: only drop employer when that field is switched off.
            let mut disabled_cols = HashSet::new();
            if disabled.contains("employer") {
                disabled_cols.insert("employer".into());
            }
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: None,
                columns: columns_without_disabled(&columns, &disabled_cols),
                rows: Value::Array(rows),
                personal_data: true,
                purpose,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_birthdays() {
    let meta = meta_from_catalog("masterdata.birthdays", SENSITIVE, true)
        .expect("catalog")
        .with_personal_data_kind("sensitive")
        .with_parameters(period_params())
        .with_purposes(vec![
            list_purpose(
                "internal",
                "intern für den Kommandanten",
                "internal for the commander",
                None,
                None,
            ),
            list_purpose(
                "posting",
                "Aushang (nur mit Einwilligung)",
                "Posting (only with consent)",
                Some(&["birthday", "name", "department"]),
                None,
            ),
        ]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("birthday", "Geburtstag", "Birthday", None, None),
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("age", "Alter", "Age", Some(0.6), Some("right")),
        list_column("milestone", "Rund", "Milestone", Some(0.6), None),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
    ]);
    register_list(meta, move |auth, user, params, language, purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let today = berlin_today();
            let from = params
                .get("from")
                .and_then(Value::as_str)
                .unwrap_or(today.as_str())
                .to_string();
            let to = params
                .get("to")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("{}-12-31", &from[..4.min(from.len())]));
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let mut rows_db =
                load_persons(&auth, &user, SENSITIVE, department_id, None, ALL_EXCEPT_LEFT).await?;
            let posting = purpose.as_deref() == Some("posting");
            // Nest: posting only with consent `masterdata.birthdays-posting`.
            let privacy_off = forga_core::modules_api::inactive_ids(&auth.db.pool).await?.contains("privacy");
            if posting && !privacy_off {
                let ids: Vec<String> = rows_db.iter().map(|r| r.get("id")).collect();
                let consented: HashSet<String> = if ids.is_empty() {
                    HashSet::new()
                } else {
                    sqlx::query_scalar(
                        r#"select distinct c.person_id
                           from privacy.consent c
                           where c.person_id = any($1)
                             and c.withdrawn_on is null and c.superseded_on is null
                             and c.key in (
                               select elem->>'key'
                               from core.setting s,
                                    lateral jsonb_array_elements(coalesce(s.value->'consents', s.value)) elem
                               where s.section = 'privacy.consents'
                                 and elem->'effects' ? 'masterdata.birthdays-posting'
                             )"#,
                    )
                    .bind(&ids)
                    .fetch_all(&auth.db.pool)
                    .await
                    .unwrap_or_else(forga_core::error::log_default)
                    .into_iter()
                    .collect()
                };
                rows_db.retain(|r| consented.contains(&r.get::<String, _>("id")));
            }
            let rules = crate::common::membership_rules(&auth.db.pool).await?;
            let milestone_ages: HashSet<i32> =
                [rules.youth_end_age, rules.minimum_age_incidents]
                    .into_iter()
                    .collect();
            let departments = departments(&auth).await?;
            let from_year: i32 = from.get(..4).and_then(|s| s.parse().ok()).unwrap_or(0);
            let to_year: i32 = to.get(..4).and_then(|s| s.parse().ok()).unwrap_or(from_year);
            let mut person_ids = HashSet::new();
            let mut rows: Vec<Value> = Vec::new();
            for r in rows_db {
                let Some(birth) = r.get::<Option<String>, _>("birth_date") else {
                    continue;
                };
                if birth.len() < 10 {
                    continue;
                }
                // Nest: `${year}${birthDate.slice(4)}` → `YYYY-MM-DD`.
                let suffix = &birth[4..]; // `-MM-DD`
                let birth_year: i32 = birth[..4].parse().unwrap_or(0);
                let id: String = r.get("id");
                let dept = r.get::<Option<String>, _>("department_id").unwrap_or_default();
                let display_name = format!(
                    "{}, {}",
                    r.get::<String, _>("last_name"),
                    r.get::<String, _>("first_name")
                );
                for year in from_year..=to_year {
                    let birthday = format!("{year}{suffix}");
                    if birthday.as_str() < from.as_str() || birthday.as_str() > to.as_str() {
                        continue;
                    }
                    let age = year - birth_year;
                    let milestone = if age % 10 == 0 || milestone_ages.contains(&age) {
                        "*"
                    } else {
                        ""
                    };
                    person_ids.insert(id.clone());
                    rows.push(json!({
                        "birthday": birthday,
                        "name": display_name,
                        "age": age,
                        "milestone": milestone,
                        "department": departments.get(&dept).cloned().unwrap_or_default(),
                    }));
                }
            }
            rows.sort_by(|a, b| {
                a.get("birthday")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.get("birthday").and_then(Value::as_str).unwrap_or(""))
            });
            let person_id_list: Vec<String> = person_ids.into_iter().collect();
            log_list_access(&auth, &user, &person_id_list).await;
            let posting_note = if posting {
                if language == "en" {
                    " · posting"
                } else {
                    " · Aushang"
                }
            } else {
                ""
            };
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(format!("{from} – {to}{posting_note}")),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose,
                person_ids: Some(person_id_list),
            })
        }
    });
}

fn register_jubilees() {
    let meta = meta_from_catalog("masterdata.jubilees", READ, true)
        .expect("catalog")
        .with_parameters(vec![
            list_param("year", "Jahr", "Year", "year"),
            department_param(),
        ]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("joinedOn", "Eintritt", "Joined", None, None),
        list_column("years", "Jahre", "Years", Some(0.6), Some("right")),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let year = params
                .get("year")
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                .map(|y| y as i32)
                .unwrap_or_else(this_year);
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let rows_db =
                load_persons(&auth, &user, READ, department_id, None, ALL_EXCEPT_LEFT).await?;
            let departments = departments(&auth).await?;
            let rules = membership_rules(&auth.db.pool).await?;
            let milestones: HashSet<i32> = rules.jubilee_years.into_iter().collect();
            let mut person_ids = Vec::new();
            let mut rows: Vec<Value> = Vec::new();
            for r in rows_db {
                let Some(joined) = r.get::<Option<String>, _>("joined_on") else {
                    continue;
                };
                if joined.len() < 4 {
                    continue;
                }
                let joined_year: i32 = joined[..4].parse().unwrap_or(0);
                let years = year - joined_year;
                if !milestones.contains(&years) {
                    continue;
                }
                let id: String = r.get("id");
                person_ids.push(id);
                let dept = r.get::<Option<String>, _>("department_id").unwrap_or_default();
                rows.push(json!({
                    "name": format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                    "years": years,
                    "joinedOn": joined,
                    "department": departments.get(&dept).cloned().unwrap_or_default(),
                }));
            }
            rows.sort_by(|a, b| {
                b.get("years")
                    .and_then(Value::as_i64)
                    .cmp(&a.get("years").and_then(Value::as_i64))
            });
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(year.to_string()),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_qualification_matrix() {
    let meta = meta_from_catalog("masterdata.qualification-matrix", READ, true)
        .expect("catalog")
        .with_orientation("landscape")
        .with_parameters(vec![department_param()]);
    let name = meta.name.clone();
    register_list(meta, move |auth, user, params, language, _purpose| {
        let name = name.clone();
        async move {
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let rows_db =
                load_persons(&auth, &user, READ, department_id, None, ALL_EXCEPT_LEFT).await?;
            let today = berlin_today();
            let catalog = sqlx::query(
                r#"select key, name from masterdata.catalog_entry
                   where kind = 'qualification' and active
                   order by sort_order, key"#,
            )
            .fetch_all(&auth.db.pool)
            .await?;
            let mut columns = vec![list_column("name", "Name", "Name", Some(2.0), None)];
            let mut qual_keys = Vec::new();
            for c in &catalog {
                let key: String = c.get("key");
                let label_obj: Value = c.get("name");
                columns.push(json!({
                    "key": key,
                    "label": label_obj,
                    "width": 0.8,
                    "align": "center"
                }));
                qual_keys.push(key);
            }
            let ids: Vec<String> = rows_db.iter().map(|r| r.get("id")).collect();
            let mut held: HashMap<String, HashSet<String>> = HashMap::new();
            if !ids.is_empty() {
                for r in sqlx::query(
                    r#"select person_id::text as person_id, qualification
                       from masterdata.person_qualification
                       where person_id::text = any($1)
                         and (valid_until is null or valid_until::text >= $2)"#,
                )
                .bind(&ids)
                .bind(&today)
                .fetch_all(&auth.db.pool)
                .await?
                {
                    held.entry(r.get("person_id"))
                        .or_default()
                        .insert(r.get("qualification"));
                }
            }
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = rows_db
                .into_iter()
                .map(|r| {
                    let id: String = r.get("id");
                    person_ids.push(id.clone());
                    let mut row = serde_json::Map::new();
                    row.insert(
                        "name".into(),
                        json!(format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name"))),
                    );
                    let person_held = held.get(&id);
                    for key in &qual_keys {
                        let mark = if person_held.is_some_and(|h| h.contains(key)) {
                            "x"
                        } else {
                            ""
                        };
                        row.insert(key.clone(), json!(mark));
                    }
                    Value::Object(row)
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: None,
                columns: Value::Array(columns),
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_breathing_apparatus() {
    let meta = meta_from_catalog("masterdata.breathing-apparatus", READ, true)
        .expect("catalog")
        .with_parameters(vec![department_param()]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
        list_column("acquiredOn", "Erworben", "Acquired", None, None),
        list_column("validUntil", "Gültig bis", "Valid until", None, None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let today = berlin_today();
            let persons =
                load_persons(&auth, &user, READ, department_id, None, ALL_EXCEPT_LEFT).await?;
            let ids: Vec<String> = persons.iter().map(|r| r.get("id")).collect();
            let mut quals: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
            if !ids.is_empty() {
                let qrows = sqlx::query(
                    r#"select distinct on (person_id) person_id::text as person_id,
                              acquired_on::text as acquired_on, valid_until::text as valid_until
                       from masterdata.person_qualification
                       where person_id::text = any($1)
                         and qualification = 'breathing-apparatus'
                         and (valid_until is null or valid_until::text >= $2)
                       order by person_id, acquired_on desc"#,
                )
                .bind(&ids)
                .bind(&today)
                .fetch_all(&auth.db.pool)
                .await?;
                for q in qrows {
                    quals.insert(
                        q.get("person_id"),
                        (q.get("acquired_on"), q.get("valid_until")),
                    );
                }
            }
            let departments = departments(&auth).await?;
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = persons
                .into_iter()
                .filter_map(|r| {
                    let id: String = r.get("id");
                    let (acquired, valid) = quals.get(&id)?.clone();
                    person_ids.push(id);
                    let dept = r.get::<Option<String>, _>("department_id").unwrap_or_default();
                    Some(json!({
                        "name": format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                        "department": departments.get(&dept).cloned().unwrap_or_default(),
                        "acquiredOn": acquired,
                        "validUntil": valid,
                    }))
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: None,
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_probation() {
    let meta = meta_from_catalog("masterdata.probation", READ, true)
        .expect("catalog")
        .with_parameters(vec![department_param()]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
        list_column("joinedOn", "Eintritt", "Joined", None, None),
        list_column("probationEndsOn", "Ende Probezeit", "Probation ends", None, None),
        list_column("basicTraining", "Truppmann Teil 1", "Basic training", Some(1.0), Some("center")),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let rows_db =
                load_persons(&auth, &user, READ, department_id, Some("probation"), &["probation"])
                    .await?;
            let departments = departments(&auth).await?;
            let rules = membership_rules(&auth.db.pool).await?;
            let required = rules.probation_qualifications;
            let today = berlin_today();
            let ids: Vec<String> = rows_db.iter().map(|r| r.get("id")).collect();
            let mut held: HashMap<String, HashSet<String>> = HashMap::new();
            if !ids.is_empty() && !required.is_empty() {
                for r in sqlx::query(
                    r#"select person_id::text as person_id, qualification
                       from masterdata.person_qualification
                       where person_id::text = any($1)
                         and qualification = any($2)
                         and (valid_until is null or valid_until::text >= $3)"#,
                )
                .bind(&ids)
                .bind(&required)
                .bind(&today)
                .fetch_all(&auth.db.pool)
                .await?
                {
                    held.entry(r.get("person_id"))
                        .or_default()
                        .insert(r.get("qualification"));
                }
            }
            let mut person_ids = Vec::new();
            let mut rows: Vec<Value> = rows_db
                .into_iter()
                .map(|r| {
                    let id: String = r.get("id");
                    let person_held = held.get(&id);
                    let basic_training = required
                        .iter()
                        .all(|q| person_held.is_some_and(|h| h.contains(q)));
                    person_ids.push(id);
                    let dept = r.get::<Option<String>, _>("department_id").unwrap_or_default();
                    json!({
                        "name": format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                        "department": departments.get(&dept).cloned().unwrap_or_default(),
                        "joinedOn": r.get::<Option<String>, _>("joined_on"),
                        "probationEndsOn": r.get::<Option<String>, _>("probation_ends_on"),
                        "basicTraining": basic_training,
                    })
                })
                .collect();
            rows.sort_by(|a, b| {
                a.get("probationEndsOn")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.get("probationEndsOn").and_then(Value::as_str).unwrap_or(""))
            });
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: None,
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_age_limits() {
    let meta = meta_from_catalog("masterdata.age-limits", SENSITIVE, true)
        .expect("catalog")
        .with_personal_data_kind("sensitive")
        .with_parameters(vec![
            list_param("year", "Jahr", "Year", "year"),
            department_param(),
        ])
        .with_purposes(vec![list_purpose(
            "planning",
            "Planung der Übertritte (ohne Geburtsdatum)",
            "Planning of transfers (without date of birth)",
            Some(&["name", "age", "meaning", "department"]),
            None,
        )]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("birthDate", "Geburtsdatum", "Date of birth", None, None),
        list_column("age", "Alter", "Age", Some(0.5), Some("right")),
        list_column("meaning", "Bedeutung", "Meaning", Some(3.0), None),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
    ]);
    register_list(meta, move |auth, user, params, language, purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let year = params
                .get("year")
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                .map(|y| y as i32)
                .unwrap_or_else(this_year);
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let rows_db =
                load_persons(&auth, &user, SENSITIVE, department_id, None, ALL_EXCEPT_LEFT).await?;
            let departments = departments(&auth).await?;
            let rules = membership_rules(&auth.db.pool).await?;
            // Nest: ages from membership settings; several meanings of one age are joined.
            let limits: Vec<(i32, (&str, &str))> = vec![
                (
                    rules.minimum_age_operational,
                    (
                        "Aufnahme in die Einsatzabteilung möglich",
                        "May join the operational department",
                    ),
                ),
                (
                    rules.minimum_age_incidents,
                    ("Einsatzdienst möglich", "Incident duty possible"),
                ),
                (
                    rules.youth_end_age,
                    ("Ende Jugendfeuerwehr", "End of youth fire brigade"),
                ),
                (
                    rules.veterans_application_age,
                    (
                        "Antrag Altersabteilung möglich",
                        "May apply for veterans department",
                    ),
                ),
                (
                    rules.age_limit_operational,
                    (
                        "Altersgrenze Einsatzabteilung",
                        "Age limit operational department",
                    ),
                ),
            ];
            let mut person_ids = Vec::new();
            let mut rows: Vec<Value> = Vec::new();
            for r in rows_db {
                let Some(birth) = r.get::<Option<String>, _>("birth_date") else {
                    continue;
                };
                if birth.len() < 4 {
                    continue;
                }
                let birth_year: i32 = birth[..4].parse().unwrap_or(0);
                let age = year - birth_year;
                let meanings: Vec<&str> = limits
                    .iter()
                    .filter(|(limit_age, _)| *limit_age == age)
                    .map(|(_, (de, en))| if language == "en" { *en } else { *de })
                    .collect();
                if meanings.is_empty() {
                    continue;
                }
                let id: String = r.get("id");
                person_ids.push(id);
                let dept = r.get::<Option<String>, _>("department_id").unwrap_or_default();
                rows.push(json!({
                    "name": format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                    "age": age,
                    "birthDate": birth,
                    "meaning": meanings.join(" / "),
                    "department": departments.get(&dept).cloned().unwrap_or_default(),
                }));
            }
            log_list_access(&auth, &user, &person_ids).await;
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(year.to_string()),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_vehicles() {
    let meta = meta_from_catalog("masterdata.vehicles", READ, false)
        .expect("catalog")
        .with_orientation("landscape")
        .with_parameters(vec![department_param()]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("designation", "Fahrzeug", "Vehicle", Some(1.5), None),
        list_column("radioCallSign", "Funkrufname", "Call sign", Some(1.8), None),
        list_column("type", "Typ", "Type", None, None),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
        list_column("station", "Wache", "Station", Some(1.5), None),
        list_column("seats", "Plätze", "Seats", Some(0.6), Some("right")),
        list_column("statisticsCategory", "Statistik", "Statistics", Some(0.8), None),
    ]);
    register_list(meta, move |auth, _user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let types = catalog_labels(&auth, "vehicle-type", &language).await?;
            let rows: Vec<Value> = sqlx::query(
                r#"select v.designation, v.radio_call_sign, v.vehicle_type, v.seats, v.statistics_category,
                          d.name as department_name, s.name as station_name
                   from masterdata.vehicle v
                   left join masterdata.department d on d.id = v.department_id
                   left join masterdata.station s on s.id = v.station_id
                   where v.status <> 'retired'
                     and ($1::text is null or v.department_id::text = $1)
                   order by v.designation, v.ctid"#,
            )
            .bind(department_id)
            .fetch_all(&auth.db.pool)
            .await?
            .into_iter()
            .map(|r| {
                let vehicle_type: String = r.get("vehicle_type");
                json!({
                    "designation": r.get::<String, _>("designation"),
                    "radioCallSign": r.get::<String, _>("radio_call_sign"),
                    "type": catalog_entry(&types, Some(&vehicle_type)),
                    "department": r.get::<Option<String>, _>("department_name").unwrap_or_default(),
                    "station": r.get::<Option<String>, _>("station_name").unwrap_or_default(),
                    "seats": r.get::<i32, _>("seats"),
                    "statisticsCategory": r.get::<Option<String>, _>("statistics_category").unwrap_or_default(),
                })
            })
            .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: None,
                columns,
                rows: Value::Array(rows),
                personal_data: false,
                purpose: None,
                person_ids: None,
            })
        }
    });
}

fn register_strength() {
    let meta = meta_from_catalog("masterdata.strength", READ, false).expect("catalog");
    let name = meta.name.clone();
    let columns = json!([
        list_column("department", "Abteilung", "Department", Some(2.0), None),
        list_column("active", "Aktiv", "Active", Some(1.0), Some("right")),
        list_column("probation", "Probezeit", "Probation", Some(1.0), Some("right")),
        list_column("youth", "Jugend", "Youth", Some(1.0), Some("right")),
        list_column("veterans", "Altersabteilung", "Veterans", Some(1.0), Some("right")),
        list_column("passive", "Passiv", "Passive", Some(1.0), Some("right")),
        list_column("female", "Davon weiblich", "Thereof female", Some(1.0), Some("right")),
        list_column("total", "Gesamt", "Total", Some(1.0), Some("right")),
    ]);
    register_list(meta, move |auth, user, _params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            // Nest: filtered(READ) then group by primary department + Gesamt row.
            let persons = load_persons(&auth, &user, READ, None, None, ALL_EXCEPT_LEFT).await?;
            let departments = departments(&auth).await?;
            let mut by_dept: HashMap<String, Vec<(String, Option<String>)>> = HashMap::new();
            for r in &persons {
                let dept = r
                    .get::<Option<String>, _>("department_id")
                    .unwrap_or_default();
                by_dept.entry(dept).or_default().push((
                    r.get::<String, _>("status"),
                    r.get::<Option<String>, _>("gender"),
                ));
            }
            fn strength_row(department: &str, list: &[(String, Option<String>)]) -> Value {
                let count = |status: &str| list.iter().filter(|(s, _)| s == status).count() as i32;
                json!({
                    "department": department,
                    "active": count("active"),
                    "probation": count("probation"),
                    "youth": count("youth"),
                    "veterans": count("veterans"),
                    "passive": count("passive"),
                    "female": list.iter().filter(|(_, g)| g.as_deref() == Some("female")).count() as i32,
                    "total": list.len() as i32,
                })
            }
            let mut rows: Vec<Value> = by_dept
                .iter()
                .map(|(id, list)| {
                    let label = departments.get(id).cloned().unwrap_or_else(|| "–".into());
                    strength_row(&label, list)
                })
                .collect();
            rows.sort_by(|a, b| {
                a.get("department")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.get("department").and_then(Value::as_str).unwrap_or(""))
            });
            let all: Vec<(String, Option<String>)> = persons
                .iter()
                .map(|r| {
                    (
                        r.get::<String, _>("status"),
                        r.get::<Option<String>, _>("gender"),
                    )
                })
                .collect();
            let total_label = if language == "en" { "Total" } else { "Gesamt" };
            rows.push(strength_row(total_label, &all));
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: None,
                columns,
                rows: Value::Array(rows),
                personal_data: false,
                purpose: None,
                person_ids: None,
            })
        }
    });
}

fn register_course_nominations() {
    let meta = meta_from_catalog("masterdata.course-nominations", PLAN, true)
        .expect("catalog")
        .with_personal_data_kind("names")
        .with_orientation("landscape")
        .with_parameters(vec![department_param()]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("course", "Lehrgang", "Course", Some(1.6), None),
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
        list_column("priority", "Priorität", "Priority", Some(0.7), None),
        list_column("desiredPeriod", "Gewünscht", "Desired", Some(0.8), None),
        list_column("run", "Termin", "Date", Some(1.0), None),
        list_column("status", "Status", "Status", Some(1.0), None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let visible = visible_person_ids(&auth, &user, PLAN).await?;
            let rows_db = sqlx::query(
                r#"select n.person_id::text as person_id, n.status, n.priority, n.desired_period,
                          c.key as course_key, c.name as course_name,
                          r.starts_on::text as run_starts, r.ends_on::text as run_ends,
                          p.last_name, p.first_name,
                          (select m.department_id::text from masterdata.membership m
                             where m.person_id = p.id
                               and m."from" <= current_date
                               and (m."to" is null or m."to" >= current_date)
                             order by m."primary" desc, m."from" desc limit 1) as department_id
                   from masterdata.course_nomination n
                   join masterdata.course c on c.id = n.course_id
                   join masterdata.person p on p.id = n.person_id
                   left join masterdata.course_run r on r.id = n.run_id
                   where n.status = any($1)
                     and ($2::text is null or exists (
                           select 1 from masterdata.membership m
                           where m.person_id = p.id
                             and m.department_id::text = $2
                             and m."from" <= current_date
                             and (m."to" is null or m."to" >= current_date)))
                   order by c.sort_order, n.priority, n.created_at"#,
            )
            .bind(OPEN_NOMINATION)
            .bind(department_id)
            .fetch_all(&auth.db.pool)
            .await?;
            let departments = departments(&auth).await.unwrap_or_default();
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = rows_db
                .into_iter()
                .filter(|r| visible.contains(&r.get::<String, _>("person_id")))
                .map(|r| {
                    let id: String = r.get("person_id");
                    person_ids.push(id);
                    let dept = r.get::<Option<String>, _>("department_id").unwrap_or_default();
                    let course_name: Value = r.get("course_name");
                    let course_key: String = r.get("course_key");
                    let course = course_name
                        .get(&language)
                        .or_else(|| course_name.get("de"))
                        .and_then(Value::as_str)
                        .unwrap_or(&course_key)
                        .to_string();
                    let run = match (
                        r.get::<Option<String>, _>("run_starts"),
                        r.get::<Option<String>, _>("run_ends"),
                    ) {
                        (Some(start), Some(end)) => format!("{start} – {end}"),
                        (Some(start), None) => start,
                        _ => String::new(),
                    };
                    let status: String = r.get("status");
                    let priority: i32 = r.get("priority");
                    json!({
                        "course": course,
                        "name": format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                        "department": departments.get(&dept).cloned().unwrap_or_default(),
                        "priority": priority_label(priority, &language),
                        "desiredPeriod": r.get::<String, _>("desired_period"),
                        "run": run,
                        "status": nomination_status_label(&status, &language),
                    })
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: None,
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_course_year() {
    let meta = meta_from_catalog("masterdata.course-year", PLAN, true)
        .expect("catalog")
        .with_personal_data_kind("names")
        .with_orientation("landscape")
        .with_parameters(vec![
            list_param("year", "Jahr", "Year", "year"),
            department_param(),
        ]);
    let name = meta.name.clone();
    // Nest `courseYear()`: course, startsOn, endsOn, location, name, department, result.
    let columns = json!([
        list_column("course", "Lehrgang", "Course", Some(1.6), None),
        list_column("startsOn", "Beginn", "Start", None, None),
        list_column("endsOn", "Ende", "End", None, None),
        list_column("location", "Ort", "Location", Some(1.2), None),
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
        list_column("result", "Ergebnis", "Result", Some(0.9), None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let year = params
                .get("year")
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                .map(|y| y as i32)
                .unwrap_or_else(this_year);
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let visible = visible_person_ids(&auth, &user, PLAN).await?;
            // Nest overlap: startsOn ≤ year-end AND (endsOn ≥ year-start OR (endsOn null AND startsOn in year)).
            let rows_db = sqlx::query(
                r#"select a.person_id::text as person_id, a.result, a.description,
                          a.starts_on::text as starts_on, a.ends_on::text as ends_on, a.location,
                          c.key as course_key, c.name as course_name,
                          p.last_name, p.first_name,
                          coalesce(
                            (select m.department_id::text from masterdata.membership m
                               where m.person_id = p.id
                                 and m."from" <= a.starts_on
                                 and (m."to" is null or m."to" >= a.starts_on)
                               order by m."primary" desc, m."from" desc limit 1),
                            (select m.department_id::text from masterdata.membership m
                               where m.person_id = p.id
                                 and (m."to" is null or m."to" >= current_date)
                               order by m."primary" desc, m."from" desc limit 1)
                          ) as department_id
                   from masterdata.course_attendance a
                   join masterdata.course c on c.id = a.course_id
                   join masterdata.person p on p.id = a.person_id
                   where a.starts_on <= ($1::text || '-12-31')::date
                     and (
                       a.ends_on >= ($1::text || '-01-01')::date
                       or (a.ends_on is null and a.starts_on >= ($1::text || '-01-01')::date)
                     )
                     and ($2::text is null or exists (
                           select 1 from masterdata.membership m
                           where m.person_id = p.id and m.department_id::text = $2))
                   order by a.starts_on"#,
            )
            .bind(year.to_string())
            .bind(department_id)
            .fetch_all(&auth.db.pool)
            .await
            .unwrap_or_else(forga_core::error::log_default);
            let departments = departments(&auth).await.unwrap_or_default();
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = rows_db
                .into_iter()
                .filter(|r| visible.contains(&r.get::<String, _>("person_id")))
                .map(|r| {
                    let id: String = r.get("person_id");
                    person_ids.push(id);
                    let dept = r.get::<Option<String>, _>("department_id").unwrap_or_default();
                    let course_name: Value = r.get("course_name");
                    let course_key: String = r.get("course_key");
                    let base = course_name
                        .get(&language)
                        .or_else(|| course_name.get("de"))
                        .and_then(Value::as_str)
                        .unwrap_or(&course_key);
                    let description: String = r.get("description");
                    let result: String = r.get("result");
                    json!({
                        "course": course_label(base, &description),
                        "startsOn": r.get::<String, _>("starts_on"),
                        "endsOn": r.get::<Option<String>, _>("ends_on"),
                        "location": r.get::<String, _>("location"),
                        "name": format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                        "department": departments.get(&dept).cloned().unwrap_or_default(),
                        "result": attendance_result_label(&result, &language),
                    })
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(year.to_string()),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_driver_licenses() {
    let meta = meta_from_catalog("masterdata.driver-licenses", LICENSE, true)
        .expect("catalog")
        .with_orientation("landscape")
        .with_parameters(vec![
            department_param(),
            list_param_select(
                "state",
                "Stand",
                "State",
                &[
                    ("classes-missing", "Klassen fehlen", "Classes missing"),
                    ("overdue", "überfällig", "overdue"),
                    ("requested", "Vorlage angefordert", "Presentation requested"),
                    ("first-check-missing", "Ersterfassung fehlt", "First check missing"),
                    ("due", "fällig", "due"),
                    ("checked", "kontrolliert", "checked"),
                ],
            ),
        ]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
        list_column("classes", "Klassen", "Classes", Some(2.5), None),
        list_column("lastCheck", "Letzte Kontrolle", "Latest check", None, None),
        list_column("method", "Art", "Method", Some(1.5), None),
        list_column("examiner", "Prüfer", "Examiner", Some(1.5), None),
        list_column("token", "Transponder", "Transponder", Some(0.8), None),
        list_column("state", "Stand", "State", Some(1.2), None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let state_filter = params.get("state").and_then(Value::as_str);
            let rows_db =
                load_persons(&auth, &user, LICENSE, department_id, None, &["active", "probation"])
                    .await?;
            let departments = departments(&auth).await?;
            let license_settings = settings(&auth.db.pool).await?;
            let as_of = berlin_today();
            let ids: Vec<String> = rows_db.iter().map(|r| r.get("id")).collect();
            let mut last_check: HashMap<String, (String, String, String)> = HashMap::new();
            let mut tokens: HashSet<String> = HashSet::new();
            let mut open_requests: HashMap<String, Vec<String>> = HashMap::new();
            if !ids.is_empty() {
                for r in sqlx::query(
                    r#"select distinct on (c.person_id) c.person_id::text as person_id,
                              c.checked_on::text as checked_on, c.method,
                              coalesce(p.first_name || ' ' || p.last_name, '') as checked_by_id
                       from masterdata.driver_license_check c
                       left join masterdata.person p on p.id = c.checked_by_id
                       where c.person_id::text = any($1) and c.cancelled_at is null
                       order by c.person_id, c.checked_on desc, c.recorded_at desc"#,
                )
                .bind(&ids)
                .fetch_all(&auth.db.pool)
                .await
                .unwrap_or_else(forga_core::error::log_default)
                {
                    last_check.insert(
                        r.get("person_id"),
                        (r.get("checked_on"), r.get("method"), r.get("checked_by_id")),
                    );
                }
                tokens = sqlx::query_scalar(
                    r#"select person_id::text from masterdata.driver_license_token
                       where person_id::text = any($1) and revoked_at is null"#,
                )
                .bind(&ids)
                .fetch_all(&auth.db.pool)
                .await
                .unwrap_or_else(forga_core::error::log_default)
                .into_iter()
                .collect();
                for r in sqlx::query(
                    r#"select person_id::text as person_id, due_on::text as due_on
                       from masterdata.driver_license_request
                       where person_id::text = any($1)
                         and completed_by_check_id is null and withdrawn_at is null
                       order by due_on"#,
                )
                .bind(&ids)
                .fetch_all(&auth.db.pool)
                .await
                .unwrap_or_else(forga_core::error::log_default)
                {
                    open_requests
                        .entry(r.get("person_id"))
                        .or_default()
                        .push(r.get("due_on"));
                }
            }
            let yes = if language == "en" { "yes" } else { "ja" };
            let no = if language == "en" { "no" } else { "nein" };
            let mut person_ids = Vec::new();
            let mut rows = Vec::new();
            for r in rows_db {
                let id: String = r.get("id");
                let Ok(uuid) = Uuid::parse_str(&id) else {
                    continue;
                };
                let status: String = r.get("status");
                let license = read_driver_license(&r.get::<Value, _>("driver_license"));
                let quals = valid_qualifications(&auth.db.pool, uuid, &as_of).await.unwrap_or_default();
                let checks = load_checks(&auth.db.pool, uuid).await.unwrap_or_default();
                let reqs = open_requests.get(&id).cloned().unwrap_or_default();
                let computed = license_status(
                    &status,
                    &license,
                    &quals,
                    &check_tuple(&checks),
                    &reqs,
                    &license_settings,
                    &as_of,
                );
                let Some(state) = computed.state else {
                    continue;
                };
                if !computed.monitored {
                    continue;
                }
                if state_filter.is_some_and(|s| s != state) {
                    continue;
                }
                person_ids.push(id.clone());
                let dept = r.get::<Option<String>, _>("department_id").unwrap_or_default();
                let classes = license
                    .get("classes")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|c| {
                                let cls = c.get("class").and_then(Value::as_str)?;
                                match c.get("expiresOn").and_then(Value::as_str) {
                                    Some(exp) if language == "de" => {
                                        let fmt = if exp.len() == 10 {
                                            format!("{}.{}.{}", &exp[8..10], &exp[5..7], &exp[0..4])
                                        } else {
                                            exp.to_string()
                                        };
                                        Some(format!("{cls} bis {fmt}"))
                                    }
                                    Some(exp) => Some(format!("{cls} until {exp}")),
                                    None => Some(cls.to_string()),
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                let (last, method, examiner) = last_check
                    .get(&id)
                    .map(|(d, m, e)| (Some(d.clone()), method_label(m, &language), e.clone()))
                    .unwrap_or((None, String::new(), String::new()));
                rows.push(json!({
                    "name": format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                    "department": departments.get(&dept).cloned().unwrap_or_default(),
                    "classes": classes,
                    "lastCheck": last,
                    "method": method,
                    "examiner": examiner,
                    "token": if tokens.contains(&id) { yes } else { no },
                    "state": license_state_label(state, &language),
                }));
            }
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: None,
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_driver_license_checks() {
    let meta = meta_from_catalog("masterdata.driver-license-checks", LICENSE, true)
        .expect("catalog")
        .with_orientation("landscape")
        .with_parameters(period_params());
    let name = meta.name.clone();
    let columns = json!([
        list_column("checkedOn", "Datum", "Date", None, None),
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
        list_column("classes", "Klassen und Befristung", "Classes and expiry", Some(3.0), None),
        list_column("method", "Art", "Method", Some(1.6), None),
        list_column("examiner", "Prüfer", "Examiner", Some(1.5), None),
        list_column("original", "Original vorgelegt", "Original presented", Some(0.9), None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let to = params
                .get("to")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(berlin_today);
            let from = params
                .get("from")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("{}-01-01", &to[..4.min(to.len())]));
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let visible = load_persons(
                &auth,
                &user,
                LICENSE,
                department_id,
                None,
                ALL_EXCEPT_LEFT,
            )
            .await?;
            let visible_ids: HashSet<String> = visible.iter().map(|r| r.get("id")).collect();
            if visible_ids.is_empty() {
                return Ok(ListData {
                    title: list_title(&name, &language),
                    subtitle: Some(format!("{from} – {to}")),
                    columns,
                    rows: Value::Array(vec![]),
                    personal_data: true,
                    purpose: None,
                    person_ids: Some(vec![]),
                });
            }
            let ids: Vec<String> = visible_ids.iter().cloned().collect();
            let rows_db = sqlx::query(
                r#"select c.checked_on::text as checked_on, c.method, c.original_presented, c.classes,
                          c.person_id::text as person_id, c.checked_by_id::text as checked_by_id, c.device,
                          p.last_name, p.first_name,
                          cb.first_name as checker_first, cb.last_name as checker_last,
                          (select m.department_id::text from masterdata.membership m
                             where m.person_id = p.id and m."to" is null
                             order by m."primary" desc, m."from" desc limit 1) as department_id
                   from masterdata.driver_license_check c
                   join masterdata.person p on p.id = c.person_id
                   left join masterdata.person cb on cb.id = c.checked_by_id
                   where c.cancelled_at is null
                     and c.checked_on >= $1::date and c.checked_on <= $2::date
                     and c.person_id::text = any($3)
                   order by c.checked_on, c.recorded_at"#,
            )
            .bind(&from)
            .bind(&to)
            .bind(&ids)
            .fetch_all(&auth.db.pool)
            .await
            .unwrap_or_else(forga_core::error::log_default);
            let departments = departments(&auth).await.unwrap_or_default();
            let yes = if language == "en" { "yes" } else { "ja" };
            let no = if language == "en" { "no" } else { "nein" };
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = rows_db
                .into_iter()
                .map(|r| {
                    let id: String = r.get("person_id");
                    person_ids.push(id);
                    let dept = r.get::<Option<String>, _>("department_id").unwrap_or_default();
                    let classes_val: Value = r.get("classes");
                    let classes = classes_val
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|c| {
                                    let cls = c.get("class").and_then(Value::as_str)?;
                                    match c.get("expiresOn").and_then(Value::as_str) {
                                        Some(exp) if language == "de" => {
                                            let fmt = if exp.len() == 10 {
                                                format!("{}.{}.{}", &exp[8..10], &exp[5..7], &exp[0..4])
                                            } else {
                                                exp.to_string()
                                            };
                                            Some(format!("{cls} bis {fmt}"))
                                        }
                                        Some(exp) => Some(format!("{cls} until {exp}")),
                                        None => Some(cls.to_string()),
                                    }
                                })
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default();
                    let method: String = r.get("method");
                    let examiner = match (
                        r.get::<Option<String>, _>("checker_first"),
                        r.get::<Option<String>, _>("checker_last"),
                    ) {
                        (Some(f), Some(l)) => format!("{f} {l}"),
                        _ => r
                            .get::<Option<String>, _>("device")
                            .unwrap_or_default(),
                    };
                    json!({
                        "checkedOn": r.get::<String, _>("checked_on"),
                        "name": format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                        "department": departments.get(&dept).cloned().unwrap_or_default(),
                        "classes": classes,
                        "method": method_label(&method, &language),
                        "examiner": examiner,
                        "original": if r.get::<bool, _>("original_presented") { yes } else { no },
                    })
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(format!("{from} – {to}")),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}
