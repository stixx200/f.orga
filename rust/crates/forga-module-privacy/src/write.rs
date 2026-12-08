//! Privacy write routes (Nest `ConsentsController` / `ConsentService` and `AccessReportsController` /
//! `AccessReportService`): the consent catalog, consents of persons and the own consents, access reports.
//!
//! Consents are historized (`privacy.consent` in `core.history`, with `forga_core::history`); the catalog lives in
//! the setting `privacy.consents` (history entry of `core.setting`); audit entries like Nest.
//!
//! Access-report PDF generation uses `PersonDataRegistry` (`describePerson`) and `forga_core::documents`
//! (pragmatic letter PDF). Download (`GET …/file`), hand-over (incl. self-service “ready” e-mail), list reads and
//! `privacy.access-report` read log entries match Nest. Third-party reports live in `third_parties`
//! (`GET/POST …/third-parties…`) with `forga_core::third_party` sources.
//!
//! Restrictions / information live in `person_privacy`; data breaches in `breaches`; requests in `requests`;
//! texts/notice in `texts`/`notice`; processing register in `register`.

use std::collections::{HashMap, HashSet};

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use forga_core::access::{grant, Grant};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::crypto::{decrypt_bytes, server_key};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor, HistoryEntry};
use forga_core::mail::{self, Mail};
use forga_core::notifications;
use forga_core::person_data::{
    create_describe_context, describe_person, format_report_day, Language, PersonDataBlock,
};
use forga_core::validate::{berlin_today, check_date, invalid, parse_body};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

pub(crate) const PRIVACY_MANAGE: &str = "privacy.manage";
const CONSENTS_PERMISSION: &str = "privacy.consents";
const SETTING_SECTION: &str = "privacy.consents";
const CONSENT_ENTITY: &str = "privacy.consent";
const REQUEST_ENTITY: &str = "privacy.request";
const ACCESS_REPORT_AREA: &str = "privacy.access-report";
const ACCESS_REPORT_DAYS: i64 = 30;

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/privacy/consents/templates", post(insert_templates))
        .route("/api/privacy/consents/{key}", put(save_definition).delete(remove_definition))
        .route("/api/privacy/consents/{key}/review", post(review_definition))
        .route("/api/privacy/persons/{person_id}/consents", get(person_consents).post(record_consent))
        .route("/api/privacy/given-consents/{id}/withdraw", post(withdraw_consent))
        .route("/api/privacy/me/consents", get(my_consents))
        .route("/api/privacy/me/consents/{key}", put(set_my_consent))
        .route("/api/privacy/access-reports", get(list_reports).post(create_report))
        .route("/api/privacy/access-reports/preview", get(preview_report))
        .route("/api/privacy/access-reports/{id}", get(get_report))
        .route("/api/privacy/access-reports/{id}/file", get(report_file))
        .route("/api/privacy/access-reports/{id}/hand-over", post(hand_over))
        .route("/api/privacy/me/access-reports", get(my_reports))
        .route("/api/privacy/me/access-reports/{id}/file", get(my_report_file))
        .route("/api/privacy/history/{id}/redact", post(redact_history))
        .with_state(auth)
}

// ----- helpers -----

pub(crate) fn bad(code: &str) -> ForgaError {
    ForgaError::bad_request(code)
}

pub(crate) fn not_found(code: &str) -> ForgaError {
    ForgaError::new(StatusCode::NOT_FOUND, code)
}

fn conflict(code: &str) -> ForgaError {
    ForgaError::conflict(code)
}

pub(crate) fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn now_iso() -> String {
    iso(Utc::now())
}

pub(crate) fn is_uuid(value: &str) -> bool {
    value.len() == 36 && Uuid::parse_str(value).is_ok()
}

fn check_uuid(path: &str, value: &str) -> ApiResult<()> {
    if is_uuid(value) {
        Ok(())
    } else {
        Err(invalid(path, "Invalid UUID"))
    }
}

/// `403 auth.forbidden` naming the permissions of which one is needed (Nest `user.denied([...])`).
fn denied(permissions: &[&str]) -> ForgaError {
    let mut error = ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden");
    error.body.permissions = Some(permissions.iter().map(|p| p.to_string()).collect());
    error
}

/// CSRF, session and a permission held anywhere (Nest `@RequirePermissions`).
pub(crate) async fn authorize(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap, permission: &str) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    require_permission(auth, &user, permission).await?;
    Ok(user)
}

/// CSRF and session only (the service checks per person).
async fn session(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    Ok(user)
}

/// Nest `Audit.log` (writes immediately; `impersonator_id` like Nest `UserContext.impersonatorId()`).
pub(crate) async fn audit(
    pool: &PgPool,
    user_id: Option<&str>,
    impersonator_id: Option<&str>,
    action: &str,
    details: Value,
) -> ApiResult<()> {
    sqlx::query(
        r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
           values ($1, now(), $2, $3, $4, $5)"#,
    )
    .bind(Uuid::now_v7())
    .bind(user_id)
    .bind(impersonator_id)
    .bind(action)
    .bind(details)
    .execute(pool)
    .await?;
    Ok(())
}

/// Nest `AccessLog.record` via shared `forga_core::access_log` (impersonator as reader, own data skipped).
async fn record_access(pool: &PgPool, user: &AuthedUser, person_ids: &[String], area: &str) {
    let refs: Vec<Option<&str>> = person_ids.iter().map(|id| Some(id.as_str())).collect();
    forga_core::access_log::record(pool, user, &refs, area).await;
}

// ----- permissions (department tree like Nest `computeGrants(…, subDepartments)`) -----

struct Scope<'a> {
    user: &'a AuthedUser,
    parents: HashMap<String, Option<String>>,
}

impl<'a> Scope<'a> {
    async fn load(pool: &PgPool, user: &'a AuthedUser) -> ApiResult<Scope<'a>> {
        let rows = sqlx::query("select id::text as id, parent_id::text as parent_id from masterdata.department")
            .fetch_all(pool)
            .await?;
        let parents = rows
            .into_iter()
            .map(|r| (r.get::<String, _>("id"), r.get::<Option<String>, _>("parent_id")))
            .collect();
        Ok(Self { user, parents })
    }

    fn can_in(&self, permission: &str, department_id: &str) -> bool {
        match grant(self.user, permission) {
            None => false,
            Some(Grant::Brigade) => true,
            Some(Grant::Departments(ids)) => {
                let mut current = Some(department_id.to_string());
                for _ in 0..64 {
                    let Some(id) = current else { return false };
                    if ids.contains(&id) {
                        return true;
                    }
                    current = self.parents.get(&id).cloned().flatten();
                }
                false
            }
        }
    }
}

/// Departments of a person today; `None` for an unknown person.
async fn person_departments(pool: &PgPool, person_id: &str) -> ApiResult<Option<Vec<String>>> {
    let Ok(id) = Uuid::parse_str(person_id) else { return Ok(None) };
    let row = sqlx::query(
        r#"select coalesce((select array_agg(distinct m.department_id::text) from masterdata.membership m
                            where m.person_id = p.id and m."from" <= current_date
                              and (m."to" is null or m."to" >= current_date)), '{}') as department_ids
           from masterdata.person p where p.id = $1"#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| r.get("department_ids")))
}

/// Recording and reading consents: `privacy.manage`, or `privacy.consents` for a department of the person.
async fn may_record(pool: &PgPool, scope: &Scope<'_>, person_id: &str) -> ApiResult<bool> {
    if grant(scope.user, PRIVACY_MANAGE).is_some() {
        return Ok(true);
    }
    match grant(scope.user, CONSENTS_PERMISSION) {
        None => Ok(false),
        Some(Grant::Brigade) => Ok(true),
        Some(Grant::Departments(_)) => {
            let departments = person_departments(pool, person_id).await?.unwrap_or_default();
            Ok(departments.iter().any(|d| scope.can_in(CONSENTS_PERMISSION, d)))
        }
    }
}

async fn assert_may_record(pool: &PgPool, scope: &Scope<'_>, person_id: &str) -> ApiResult<()> {
    if may_record(pool, scope, person_id).await? {
        Ok(())
    } else {
        Err(denied(&[PRIVACY_MANAGE, CONSENTS_PERMISSION]))
    }
}

async fn assert_person(pool: &PgPool, person_id: &str) -> ApiResult<()> {
    if person_departments(pool, person_id).await?.is_none() {
        return Err(not_found("privacy.personUnknown"));
    }
    Ok(())
}

/// Persons under 18 today (consents of minors are given by their legal guardians).
async fn is_minor(pool: &PgPool, person_id: &str) -> ApiResult<bool> {
    let Ok(id) = Uuid::parse_str(person_id) else { return Ok(false) };
    let minor: Option<bool> = sqlx::query_scalar(
        "select birth_date is not null and age(current_date, birth_date) < interval '18 years' from masterdata.person where id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(minor.unwrap_or(false))
}

// ----- settings (catalog) -----

/// Writes the section like Nest `SettingsService.set` with its `core.setting` history entry.
pub(crate) async fn save_setting(conn: &mut PgConnection, user: &AuthedUser, section: &str, value: Value) -> ApiResult<()> {
    let before: Option<Value> = sqlx::query_scalar("select value from core.setting where section = $1 for update")
        .bind(section)
        .fetch_optional(&mut *conn)
        .await?;
    let changes = match &before {
        None => {
            sqlx::query("insert into core.setting (section, value, version) values ($1, $2, 1)")
                .bind(section)
                .bind(&value)
                .execute(&mut *conn)
                .await?;
            Some(json!({ "value": { "old": Value::Null, "new": &value } }))
        }
        Some(old) if old == &value => None,
        Some(old) => {
            sqlx::query("update core.setting set value = $2, version = version + 1 where section = $1")
                .bind(section)
                .bind(&value)
                .execute(&mut *conn)
                .await?;
            Some(json!({ "value": { "old": old, "new": &value } }))
        }
    };
    if let Some(changes) = changes {
        history::record_history(
            conn,
            &HistoryActor::from(user),
            HistoryEntry {
                entity: "core.setting",
                entity_id: section.to_string(),
                parent: None,
                action: if before.is_none() { history::CREATED } else { history::UPDATED },
                changes,
            },
        )
        .await?;
    }
    Ok(())
}

/// A catalog entry with the defaults of `ConsentDefinition`.
fn normalize_definition(raw: &Value) -> Value {
    let mut map: Map<String, Value> = raw.as_object().cloned().unwrap_or_default();
    map.entry("purpose").or_insert_with(|| json!({ "de": "", "en": "" }));
    map.entry("givenBy").or_insert_with(|| json!("person"));
    map.entry("effects").or_insert_with(|| json!([]));
    map.entry("active").or_insert_with(|| json!(true));
    map.entry("version").or_insert_with(|| json!(1));
    for field in ["changedAt", "changedBy", "reviewedAt", "reviewedBy"] {
        map.entry(field).or_insert(Value::Null);
    }
    Value::Object(map)
}

/// Stored settings JSON for a section, or `{}` when missing.
pub(crate) async fn setting_value(pool: &PgPool, section: &str) -> ApiResult<Value> {
    let stored: Option<Value> = sqlx::query_scalar("select value from core.setting where section = $1")
        .bind(section)
        .fetch_optional(pool)
        .await?;
    Ok(stored.unwrap_or_else(|| json!({})))
}

pub(crate) async fn catalog(pool: &PgPool) -> ApiResult<Vec<Value>> {
    let stored = setting_value(pool, SETTING_SECTION).await?;
    let stored = Some(stored);
    Ok(stored
        .as_ref()
        .and_then(|v| v.get("consents"))
        .and_then(Value::as_array)
        .map(|a| a.iter().map(normalize_definition).collect())
        .unwrap_or_default())
}

async fn save_catalog(pool: &PgPool, user: &AuthedUser, consents: Vec<Value>) -> ApiResult<()> {
    let mut tx = pool.begin().await?;
    save_setting(&mut tx, user, SETTING_SECTION, json!({ "consents": consents })).await?;
    tx.commit().await?;
    Ok(())
}

fn applies(definition: &Value) -> bool {
    definition["active"].as_bool().unwrap_or(true) && !definition["reviewedAt"].is_null()
}

/// Effects consents can have (Nest `CONSENT_EFFECTS`).
pub(crate) fn consent_effects() -> Value {
    json!([
        {
            "key": "masterdata.phone-list-mobile",
            "module": "masterdata",
            "label": { "de": "Telefonliste zeigt die Handynummer", "en": "Phone list shows the mobile number" }
        },
        {
            "key": "masterdata.birthdays-posting",
            "module": "masterdata",
            "label": { "de": "Liste „Geburtstage“, Zweck Aushang", "en": "List “Birthdays”, purpose posting" }
        }
    ])
}

const EFFECT_KEYS: &[&str] = &["masterdata.phone-list-mobile", "masterdata.birthdays-posting"];

/// Persons with a valid consent per catalog key.
async fn given_counts(pool: &PgPool) -> ApiResult<Map<String, Value>> {
    let rows = sqlx::query(
        r#"select key, count(distinct person_id)::bigint as n from privacy.consent
           where withdrawn_on is null and superseded_on is null group by key"#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| (r.get::<String, _>("key"), json!(r.get::<i64, _>("n")))).collect())
}

/// `ConsentCatalog`: the catalog, persons with a valid consent per entry, the effects.
pub(crate) async fn catalog_dto(pool: &PgPool) -> ApiResult<Value> {
    Ok(json!({
        "consents": catalog(pool).await?,
        "given": given_counts(pool).await?,
        "effects": consent_effects(),
    }))
}

// ----- catalog input -----

fn localized(path: &str, value: Option<&Value>, min: usize, max: usize, required: bool) -> ApiResult<Value> {
    let object = match value {
        Some(Value::Object(map)) => map.clone(),
        None | Some(Value::Null) if !required => Map::new(),
        _ => return Err(invalid(path, "Invalid input: expected object")),
    };
    let mut out = Map::new();
    for lang in ["de", "en"] {
        let field = format!("{path}.{lang}");
        let text = match object.get(lang) {
            Some(Value::String(s)) => s.trim().to_string(),
            None if !required => String::new(),
            _ => return Err(invalid(&field, "Invalid input: expected string")),
        };
        let len = text.chars().count();
        if len < min {
            return Err(invalid(&field, "Too small: expected string to have >=1 characters"));
        }
        if len > max {
            return Err(invalid(&field, &format!("Too big: expected string to have <={max} characters")));
        }
        out.insert(lang.into(), Value::String(text));
    }
    Ok(Value::Object(out))
}

/// `ConsentDefinitionInput` after parsing.
struct DefinitionInput {
    title: Value,
    text: Value,
    purpose: Value,
    given_by: String,
    effects: Vec<String>,
    active: bool,
    version: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DefinitionBody {
    title: Option<Value>,
    text: Option<Value>,
    purpose: Option<Value>,
    given_by: Option<String>,
    effects: Option<Vec<String>>,
    active: Option<bool>,
    version: Option<i64>,
}

fn definition_input(body: Value) -> ApiResult<DefinitionInput> {
    let body: DefinitionBody = parse_body(body)?;
    let given_by = body.given_by.ok_or_else(|| invalid("givenBy", "Invalid input: expected string"))?;
    if given_by != "person" && given_by != "person-or-guardians" {
        return Err(invalid("givenBy", "Invalid option: expected one of \"person\"|\"person-or-guardians\""));
    }
    let effects = body.effects.unwrap_or_default();
    if effects.len() > 10 {
        return Err(invalid("effects", "Too big: expected array to have <=10 items"));
    }
    if let Some(bad_effect) = effects.iter().position(|e| !EFFECT_KEYS.contains(&e.as_str())) {
        return Err(invalid(&format!("effects.{bad_effect}"), "Invalid option"));
    }
    if body.version.is_some_and(|v| v < 1) {
        return Err(invalid("version", "Too small: expected number to be >=1"));
    }
    Ok(DefinitionInput {
        title: localized("title", body.title.as_ref(), 1, 200, true)?,
        text: localized("text", body.text.as_ref(), 1, 10000, true)?,
        purpose: localized("purpose", body.purpose.as_ref(), 0, 1000, false)?,
        given_by,
        effects,
        active: body.active.unwrap_or(true),
        version: body.version,
    })
}

fn stale(current: i64, expected: Option<Value>) -> ForgaError {
    let mut params = json!({ "current": current });
    if let Some(expected) = expected.filter(|e| !e.is_null()) {
        params["expected"] = expected;
    }
    ForgaError::conflict("conflict.stale").with_params(params)
}

fn key_is_valid(key: &str) -> bool {
    let b = key.as_bytes();
    (2..=60).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// Templates of the catalog ("Vorlagen einfügen"), marked as template until reviewed (Nest `CONSENT_TEMPLATES`).
fn templates() -> Vec<(&'static str, Value)> {
    vec![
        (
            "photos-public-relations",
            json!({
                "title": { "de": "Fotos in der Öffentlichkeitsarbeit", "en": "Photos in public relations" },
                "text": {
                    "de": "[Vorlage] Ich willige ein, dass die Feuerwehr Fotos, auf denen ich zu erkennen bin, in ihrer Öffentlichkeitsarbeit verwendet [Website, Presse, soziale Medien – genau benennen]. Die Einwilligung ist freiwillig und kann jederzeit mit Wirkung für die Zukunft widerrufen werden (Art. 7 Abs. 3 DSGVO).",
                    "en": "[Template] I consent to the fire brigade using photos on which I can be recognised in its public relations [website, press, social media – name them]. The consent is voluntary and can be withdrawn at any time with effect for the future (Art. 7(3) GDPR)."
                },
                "purpose": { "de": "Öffentlichkeitsarbeit der Feuerwehr", "en": "Public relations of the fire brigade" },
                "givenBy": "person-or-guardians",
                "effects": [],
                "active": true,
            }),
        ),
        (
            "birthday-posting",
            json!({
                "title": { "de": "Geburtstag im Aushang", "en": "Birthday on the notice board" },
                "text": {
                    "de": "[Vorlage] Ich willige ein, dass mein Geburtstag (Tag und Monat, bei runden Geburtstagen das Alter) im Gerätehaus ausgehängt wird. Die Einwilligung ist freiwillig und kann jederzeit mit Wirkung für die Zukunft widerrufen werden (Art. 7 Abs. 3 DSGVO).",
                    "en": "[Template] I consent to my birthday (day and month, the age for milestone birthdays) being posted in the fire station. The consent is voluntary and can be withdrawn at any time with effect for the future (Art. 7(3) GDPR)."
                },
                "purpose": { "de": "Aushang der Geburtstage im Gerätehaus", "en": "Posting birthdays in the fire station" },
                "givenBy": "person",
                "effects": ["masterdata.birthdays-posting"],
                "active": true,
            }),
        ),
        (
            "phone-list-mobile",
            json!({
                "title": { "de": "Handynummer in der Telefonliste der Abteilung", "en": "Mobile number in the phone list of the department" },
                "text": {
                    "de": "[Vorlage] Ich willige ein, dass meine Handynummer in der Telefonliste meiner Abteilung steht, die alle Mitglieder der Abteilung erhalten. Ohne Einwilligung erreichen mich die Mitglieder über den Gruppenführer. Die Einwilligung ist freiwillig und kann jederzeit mit Wirkung für die Zukunft widerrufen werden (Art. 7 Abs. 3 DSGVO).",
                    "en": "[Template] I consent to my mobile number being in the phone list of my department that all members of the department receive. Without consent members reach me through the group leader. The consent is voluntary and can be withdrawn at any time with effect for the future (Art. 7(3) GDPR)."
                },
                "purpose": { "de": "Erreichbarkeit innerhalb der Abteilung", "en": "Reachability within the department" },
                "givenBy": "person",
                "effects": ["masterdata.phone-list-mobile"],
                "active": true,
            }),
        ),
        (
            "birthday-greeting",
            json!({
                "title": { "de": "Geburtstagsgruß durch die Feuerwehr", "en": "Birthday greeting by the fire brigade" },
                "text": {
                    "de": "[Vorlage] Ich willige ein, dass die Feuerwehr mein Geburtsdatum nutzt, um mir zum Geburtstag zu gratulieren [Weg benennen, z. B. Karte oder Besuch]. Die Einwilligung ist freiwillig und kann jederzeit mit Wirkung für die Zukunft widerrufen werden (Art. 7 Abs. 3 DSGVO).",
                    "en": "[Template] I consent to the fire brigade using my date of birth to congratulate me on my birthday [name the way, e.g. card or visit]. The consent is voluntary and can be withdrawn at any time with effect for the future (Art. 7(3) GDPR)."
                },
                "purpose": { "de": "Glückwünsche der Feuerwehr", "en": "Congratulations of the fire brigade" },
                "givenBy": "person",
                "effects": [],
                "active": true,
            }),
        ),
    ]
}

// ----- catalog handlers -----

/// `POST /api/privacy/consents/templates` – "Vorlagen einfügen": the templates not yet in the catalog.
async fn insert_templates(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let pool = &auth.db.pool;
    let mut consents = catalog(pool).await?;
    let now = now_iso();
    let mut added = Vec::new();
    for (key, template) in templates() {
        if consents.iter().any(|c| c["key"] == key) {
            continue;
        }
        let mut definition = template;
        let object = definition.as_object_mut().expect("template is an object");
        object.insert("key".into(), json!(key));
        object.insert("version".into(), json!(1));
        object.insert("changedAt".into(), json!(now));
        object.insert("changedBy".into(), json!(user.display_name));
        object.insert("reviewedAt".into(), Value::Null);
        object.insert("reviewedBy".into(), Value::Null);
        added.push(key);
        consents.push(definition);
    }
    if !added.is_empty() {
        save_catalog(pool, &user, consents).await?;
        audit(pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "privacy.consent-templates-inserted", json!({ "keys": added })).await?;
    }
    Ok(Json(catalog_dto(pool).await?))
}

/// `PUT /api/privacy/consents/{key}` – creates or changes a catalog entry; a changed title, text or purpose is a new
/// version and a template again.
async fn save_definition(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(key): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let input = definition_input(body)?;
    if !key_is_valid(&key) {
        return Err(bad("privacy.consentKeyInvalid"));
    }
    let pool = &auth.db.pool;
    let mut consents = catalog(pool).await?;
    let now = now_iso();
    let user_id = user.id.to_string();
    let existing = consents.iter().position(|c| c["key"] == key);
    match existing {
        None => {
            if input.version.is_some() {
                return Err(not_found("privacy.consentUnknown"));
            }
            consents.push(json!({
                "key": key, "title": input.title, "text": input.text, "purpose": input.purpose,
                "givenBy": input.given_by, "effects": input.effects, "active": input.active,
                "version": 1, "changedAt": now, "changedBy": user.display_name,
                "reviewedAt": null, "reviewedBy": null,
            }));
            save_catalog(pool, &user, consents).await?;
            audit(pool, Some(&user_id), user.impersonator_id().as_deref(), "privacy.consent-definition-changed", json!({ "key": key, "version": 1, "created": true })).await?;
        }
        Some(index) => {
            let current = consents[index].clone();
            let current_version = current["version"].as_i64().unwrap_or(1);
            if input.version != Some(current_version) {
                return Err(stale(current_version, input.version.map(Value::from)));
            }
            let new_version =
                current["title"] != input.title || current["text"] != input.text || current["purpose"] != input.purpose;
            let mut changed = current.as_object().cloned().unwrap_or_default();
            changed.insert("title".into(), input.title);
            changed.insert("text".into(), input.text);
            changed.insert("purpose".into(), input.purpose);
            changed.insert("givenBy".into(), json!(input.given_by));
            changed.insert("effects".into(), json!(input.effects));
            changed.insert("active".into(), json!(input.active));
            if new_version {
                changed.insert("version".into(), json!(current_version + 1));
                changed.insert("changedAt".into(), json!(now));
                changed.insert("changedBy".into(), json!(user.display_name));
                changed.insert("reviewedAt".into(), Value::Null);
                changed.insert("reviewedBy".into(), Value::Null);
            }
            let version = changed["version"].clone();
            consents[index] = Value::Object(changed);
            save_catalog(pool, &user, consents).await?;
            audit(
                pool,
                Some(&user_id),
                user.impersonator_id().as_deref(),
                "privacy.consent-definition-changed",
                json!({ "key": key, "version": version, "active": input.active }),
            )
            .await?;
        }
    }
    Ok(Json(catalog_dto(pool).await?))
}

/// `POST /api/privacy/consents/{key}/review` – "Als geprüft markieren" (body `{ version }`).
async fn review_definition(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(key): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let version = body.and_then(|Json(b)| b.get("version").cloned());
    let pool = &auth.db.pool;
    let mut consents = catalog(pool).await?;
    let index = consents.iter().position(|c| c["key"] == key).ok_or_else(|| not_found("privacy.consentUnknown"))?;
    let current = consents[index]["version"].as_i64().unwrap_or(1);
    if version != Some(json!(current)) {
        return Err(stale(current, version));
    }
    consents[index]["reviewedAt"] = json!(now_iso());
    consents[index]["reviewedBy"] = json!(user.display_name);
    save_catalog(pool, &user, consents).await?;
    audit(pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "privacy.consent-definition-reviewed", json!({ "key": key, "version": current })).await?;
    Ok(Json(catalog_dto(pool).await?))
}

/// `DELETE /api/privacy/consents/{key}` – an entry nobody consented to yet; entries with consents are deactivated instead.
async fn remove_definition(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let pool = &auth.db.pool;
    let consents = catalog(pool).await?;
    if !consents.iter().any(|c| c["key"] == key) {
        return Err(not_found("privacy.consentUnknown"));
    }
    let used: i64 = sqlx::query_scalar("select count(*)::bigint from privacy.consent where key = $1")
        .bind(&key)
        .fetch_one(pool)
        .await?;
    if used > 0 {
        return Err(conflict("privacy.consentInUse"));
    }
    save_catalog(pool, &user, consents.into_iter().filter(|c| c["key"] != key).collect()).await?;
    audit(pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "privacy.consent-definition-removed", json!({ "key": key })).await?;
    Ok(Json(catalog_dto(pool).await?))
}

// ----- consents of persons -----

const CONSENT_COLUMNS: &str = "id, person_id, key, definition_version, title, text, given_on, given_via, recorded_by, \
    withdrawn_on, withdrawn_via, withdrawn_by, request_id, superseded_on";

fn is_valid(consent: &PgRow) -> bool {
    consent.get::<Option<String>, _>("withdrawn_on").is_none() && consent.get::<Option<String>, _>("superseded_on").is_none()
}

/// `PersonConsent` DTOs with the names of the users and the number of proofs (attachments).
async fn consent_dtos(pool: &PgPool, rows: &[PgRow], catalog: &[Value]) -> ApiResult<Vec<Value>> {
    let user_ids: Vec<String> = rows
        .iter()
        .flat_map(|c| [c.get::<Option<String>, _>("recorded_by"), c.get::<Option<String>, _>("withdrawn_by")])
        .flatten()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let names: HashMap<String, String> = if user_ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query(r#"select id::text as id, display_name from core."user" where id::text = any($1)"#)
            .bind(&user_ids)
            .fetch_all(pool)
            .await?
            .into_iter()
            .map(|r| (r.get("id"), r.get("display_name")))
            .collect()
    };
    let ids: Vec<String> = rows.iter().map(|c| c.get::<Uuid, _>("id").to_string()).collect();
    let proofs: HashMap<String, i64> = if ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query(
            "select owner_id, count(*)::bigint as n from core.attachment where owner_type = 'privacy.consent' and owner_id = any($1) group by owner_id",
        )
        .bind(&ids)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|r| (r.get("owner_id"), r.get("n")))
        .collect()
    };
    Ok(rows
        .iter()
        .map(|c| {
            let id = c.get::<Uuid, _>("id").to_string();
            let key: String = c.get("key");
            let name = |column: &str| {
                c.get::<Option<String>, _>(column)
                    .and_then(|u| names.get(&u).cloned())
                    .map_or(Value::Null, Value::String)
            };
            json!({
                "id": id,
                "key": key,
                "title": c.get::<Value, _>("title"),
                "text": c.get::<Value, _>("text"),
                "version": c.get::<i32, _>("definition_version"),
                "currentVersion": catalog.iter().find(|d| d["key"] == key).map_or(Value::Null, |d| d["version"].clone()),
                "givenOn": c.get::<String, _>("given_on"),
                "givenVia": c.get::<String, _>("given_via"),
                "recordedByName": name("recorded_by"),
                "withdrawnOn": c.get::<Option<String>, _>("withdrawn_on"),
                "withdrawnVia": c.get::<Option<String>, _>("withdrawn_via"),
                "withdrawnByName": name("withdrawn_by"),
                "supersededOn": c.get::<Option<String>, _>("superseded_on"),
                "requestId": c.get::<Option<String>, _>("request_id"),
                "proofCount": proofs.get(&id).copied().unwrap_or(0),
            })
        })
        .collect())
}

async fn consent_dto(pool: &PgPool, id: Uuid) -> ApiResult<Value> {
    let row = sqlx::query(&format!("select {CONSENT_COLUMNS} from privacy.consent where id = $1"))
        .bind(id)
        .fetch_one(pool)
        .await?;
    let catalog = catalog(pool).await?;
    Ok(consent_dtos(pool, &[row], &catalog).await?.remove(0))
}

/// `GET /api/privacy/persons/{personId}/consents`.
async fn person_consents(
    State(auth): State<AuthState>,
    jar: CookieJar, headers: HeaderMap,
    Path(person_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    if !is_uuid(&person_id) {
        return Err(bad("validation.failed"));
    }
    let pool = &auth.db.pool;
    let scope = Scope::load(pool, &user).await?;
    assert_may_record(pool, &scope, &person_id).await?;
    assert_person(pool, &person_id).await?;
    let rows = sqlx::query(&format!(
        "select {CONSENT_COLUMNS} from privacy.consent where person_id = $1 order by given_on desc, created_at desc"
    ))
    .bind(&person_id)
    .fetch_all(pool)
    .await?;
    let catalog = catalog(pool).await?;
    Ok(Json(json!({
        "consents": consent_dtos(pool, &rows, &catalog).await?,
        "recordable": catalog.iter().filter(|c| applies(c)).map(|c| json!({
            "key": c["key"], "title": c["title"], "version": c["version"], "givenBy": c["givenBy"],
        })).collect::<Vec<_>>(),
        "canRecord": true,
        "minor": is_minor(pool, &person_id).await?,
    })))
}

/// Gives a consent (Nest `give`): an older valid consent of the same entry is superseded.
async fn give(
    pool: &PgPool,
    user: &AuthedUser,
    person_id: &str,
    definition: &Value,
    given_on: &str,
    via: &str,
) -> ApiResult<Uuid> {
    let version = definition["version"].as_i64().unwrap_or(1) as i32;
    let key = definition["key"].as_str().unwrap_or_default();
    let actor = HistoryActor::from(user);
    let mut tx = pool.begin().await?;
    let current: Vec<Uuid> = sqlx::query_scalar(
        "select id from privacy.consent where person_id = $1 and key = $2 and withdrawn_on is null and superseded_on is null for update",
    )
    .bind(person_id)
    .bind(key)
    .fetch_all(&mut *tx)
    .await?;
    let same_version: i64 = sqlx::query_scalar(
        "select count(*)::bigint from privacy.consent where person_id = $1 and key = $2 and withdrawn_on is null and superseded_on is null and definition_version = $3",
    )
    .bind(person_id)
    .bind(key)
    .bind(version)
    .fetch_one(&mut *tx)
    .await?;
    if same_version > 0 {
        return Err(conflict("privacy.consentGiven"));
    }
    for old in current {
        let before = history::load_fields(&mut tx, CONSENT_ENTITY, old, &[], &[]).await?.unwrap_or_default();
        sqlx::query("update privacy.consent set superseded_on = $2 where id = $1")
            .bind(old)
            .bind(given_on)
            .execute(&mut *tx)
            .await?;
        history::record_updated(&mut tx, &actor, CONSENT_ENTITY, old, None, &before, &[]).await?;
    }
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into privacy.consent (id, person_id, key, definition_version, title, text, given_on, given_via, recorded_by, created_at)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, now())"#,
    )
    .bind(id)
    .bind(person_id)
    .bind(key)
    .bind(version)
    .bind(&definition["title"])
    .bind(&definition["text"])
    .bind(given_on)
    .bind(via)
    .bind(user.id.to_string())
    .execute(&mut *tx)
    .await?;
    // Nest sets no withdrawal fields on creation (`undefined`): they stay out of the first history entry.
    history::record_created_skipping(
        &mut tx,
        &actor,
        CONSENT_ENTITY,
        id,
        None,
        &[],
        &["withdrawnOn", "withdrawnVia", "withdrawnBy", "requestId", "supersededOn"],
    )
    .await?;
    tx.commit().await?;
    audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.consent-given",
        json!({ "personId": person_id, "key": key, "version": version, "via": via }),
    )
    .await?;
    Ok(id)
}

/// `POST /api/privacy/persons/{personId}/consents` – records a consent given in writing, in person or by the guardians.
async fn record_consent(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(person_id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = session(&auth, &jar, &headers).await?;
    if !is_uuid(&person_id) {
        return Err(bad("validation.failed"));
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        key: String,
        given_on: String,
        via: String,
    }
    let input: Input = parse_body(body)?;
    if input.key.is_empty() || input.key.chars().count() > 60 {
        return Err(invalid("key", "Invalid string length"));
    }
    check_date("givenOn", &input.given_on)?;
    if !["written", "in-person", "guardians"].contains(&input.via.as_str()) {
        return Err(invalid("via", "Invalid option: expected one of \"written\"|\"in-person\"|\"guardians\""));
    }
    let pool = &auth.db.pool;
    let scope = Scope::load(pool, &user).await?;
    assert_may_record(pool, &scope, &person_id).await?;
    assert_person(pool, &person_id).await?;
    let definition = catalog(pool)
        .await?
        .into_iter()
        .find(|c| c["key"] == input.key)
        .filter(applies)
        .ok_or_else(|| bad("privacy.consentNotApplicable"))?;
    if input.given_on.as_str() > berlin_today().as_str() {
        return Err(bad("privacy.consentInFuture"));
    }
    if definition["givenBy"] == "person-or-guardians" && input.via != "guardians" && is_minor(pool, &person_id).await? {
        return Err(bad("privacy.consentGuardiansRequired"));
    }
    let id = give(pool, &user, &person_id, &definition, &input.given_on, &input.via).await?;
    Ok((StatusCode::CREATED, Json(consent_dto(pool, id).await?)))
}

/// Closes an open request as done (Nest `PrivacyRequests.closeDone`); closed requests stay as they are.
/// Also used by instant self-service after the access-report PDF is ready.
pub(crate) async fn close_request_done(pool: &PgPool, user: &AuthedUser, request_id: &str, closed_on: &str) -> ApiResult<()> {
    let Ok(id) = Uuid::parse_str(request_id) else { return Ok(()) };
    let actor = HistoryActor::from(user);
    let mut tx = pool.begin().await?;
    let row = sqlx::query("select status, received_on, person_id from privacy.request where id = $1 for update")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ForgaError::not_found())?;
    let status: String = row.get("status");
    if !["received", "in-review", "extended"].contains(&status.as_str()) {
        return Ok(());
    }
    let received_on: String = row.get("received_on");
    let closed_on = if closed_on < received_on.as_str() { received_on.as_str() } else { closed_on };
    let before = history::load_fields(&mut tx, REQUEST_ENTITY, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query("update privacy.request set status = 'done', closed_on = $2, rejection_reason = '' where id = $1")
        .bind(id)
        .bind(closed_on)
        .execute(&mut *tx)
        .await?;
    if history::record_updated(&mut tx, &actor, REQUEST_ENTITY, id, None, &before, &[]).await? {
        history::bump_version(&mut tx, REQUEST_ENTITY, id).await?;
    }
    tx.commit().await?;
    audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.request-closed",
        json!({ "requestId": request_id, "personId": row.get::<Option<String>, _>("person_id"), "status": "done" }),
    )
    .await
}

/// `POST /api/privacy/given-consents/{id}/withdraw` – withdrawal (Art. 7(3)): applies from now on; with `requestId`
/// of an open request "withdrawal of consent" of the same person the request is closed as done.
async fn withdraw_consent(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = session(&auth, &jar, &headers).await?;
    if !is_uuid(&id) {
        return Err(bad("validation.failed"));
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        withdrawn_on: String,
        via: String,
        request_id: Option<String>,
    }
    let input: Input = parse_body(body)?;
    check_date("withdrawnOn", &input.withdrawn_on)?;
    if !["written", "email", "in-person"].contains(&input.via.as_str()) {
        return Err(invalid("via", "Invalid option: expected one of \"written\"|\"email\"|\"in-person\""));
    }
    if let Some(r) = &input.request_id {
        check_uuid("requestId", r)?;
    }
    let pool = &auth.db.pool;
    let id = Uuid::parse_str(&id).map_err(|_| bad("validation.failed"))?;
    let consent = sqlx::query(&format!("select {CONSENT_COLUMNS} from privacy.consent where id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| not_found("privacy.consentUnknown"))?;
    let person_id: String = consent.get("person_id");
    let scope = Scope::load(pool, &user).await?;
    assert_may_record(pool, &scope, &person_id).await?;
    if !is_valid(&consent) {
        return Err(conflict("privacy.consentWithdrawn"));
    }
    if input.withdrawn_on.as_str() > berlin_today().as_str() {
        return Err(bad("privacy.consentInFuture"));
    }
    if input.withdrawn_on.as_str() < consent.get::<String, _>("given_on").as_str() {
        return Err(bad("privacy.withdrawnBeforeGiven"));
    }
    if let Some(request_id) = &input.request_id {
        let request = sqlx::query("select person_id, kind, status from privacy.request where id = $1")
            .bind(Uuid::parse_str(request_id).map_err(|_| bad("privacy.requestMismatch"))?)
            .fetch_optional(pool)
            .await?;
        let matches = request.is_some_and(|r| {
            r.get::<Option<String>, _>("person_id").as_deref() == Some(person_id.as_str())
                && r.get::<String, _>("kind") == "consent-withdrawal"
                && ["received", "in-review", "extended"].contains(&r.get::<String, _>("status").as_str())
        });
        if !matches {
            return Err(bad("privacy.requestMismatch"));
        }
        if grant(&user, PRIVACY_MANAGE).is_none() {
            return Err(denied(&[PRIVACY_MANAGE]));
        }
    }
    let via = if input.request_id.is_some() { "request" } else { input.via.as_str() };
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, CONSENT_ENTITY, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        "update privacy.consent set withdrawn_on = $2, withdrawn_via = $3, withdrawn_by = $4, request_id = $5 where id = $1",
    )
    .bind(id)
    .bind(&input.withdrawn_on)
    .bind(via)
    .bind(user.id.to_string())
    .bind(&input.request_id)
    .execute(&mut *tx)
    .await?;
    history::record_updated(&mut tx, &actor, CONSENT_ENTITY, id, None, &before, &[]).await?;
    tx.commit().await?;
    let mut details = json!({ "personId": person_id, "key": consent.get::<String, _>("key"), "via": via });
    if let Some(request_id) = &input.request_id {
        details["requestId"] = json!(request_id);
    }
    audit(pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "privacy.consent-withdrawn", details).await?;
    if let Some(request_id) = &input.request_id {
        close_request_done(pool, &user, request_id, &input.withdrawn_on).await?;
    }
    Ok(Json(consent_dto(pool, id).await?))
}

// ----- own consents ("My area", first sign-in) -----

fn own_person(user: &AuthedUser) -> ApiResult<String> {
    // Nest `assertOwn`: not during an impersonation and not with an API token.
    if user.impersonator.is_some() || user.via_token {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "privacy.ownConsentOnly"));
    }
    user.person_id.clone().ok_or_else(|| bad("privacy.noPerson"))
}

/// `MyConsents`: the entries that apply and the person's consents (also to entries that no longer apply).
async fn mine(pool: &PgPool, user: &AuthedUser) -> ApiResult<Value> {
    let Some(person_id) = &user.person_id else {
        return Ok(json!({ "minor": false, "consents": [] }));
    };
    let catalog = catalog(pool).await?;
    let rows = sqlx::query(&format!(
        "select {CONSENT_COLUMNS} from privacy.consent where person_id = $1 order by given_on desc, created_at desc"
    ))
    .bind(person_id)
    .fetch_all(pool)
    .await?;
    let mut keys: Vec<String> = catalog.iter().filter(|c| applies(c)).map(|c| c["key"].as_str().unwrap_or_default().to_string()).collect();
    for row in &rows {
        let key: String = row.get("key");
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    let consents: Vec<Value> = keys
        .iter()
        .map(|key| {
            let definition = catalog.iter().find(|c| c["key"] == *key);
            let applying = definition.filter(|d| applies(d));
            let latest = rows.iter().find(|c| c.get::<String, _>("key") == *key && c.get::<Option<String>, _>("superseded_on").is_none());
            let current = latest.filter(|c| c.get::<Option<String>, _>("withdrawn_on").is_none());
            json!({
                "key": key,
                "title": applying.map_or_else(|| latest.map_or(Value::Null, |l| l.get::<Value, _>("title")), |d| d["title"].clone()),
                "text": applying.map_or_else(|| latest.map_or(Value::Null, |l| l.get::<Value, _>("text")), |d| d["text"].clone()),
                "purpose": applying
                    .map(|d| d["purpose"].clone())
                    .or_else(|| definition.map(|d| d["purpose"].clone()))
                    .unwrap_or_else(|| json!({ "de": "", "en": "" })),
                "version": applying.map_or(Value::Null, |d| d["version"].clone()),
                "given": current.map_or(Value::Null, |c| json!({
                    "id": c.get::<Uuid, _>("id").to_string(),
                    "version": c.get::<i32, _>("definition_version"),
                    "givenOn": c.get::<String, _>("given_on"),
                    "via": c.get::<String, _>("given_via"),
                })),
                "withdrawnOn": latest.and_then(|l| l.get::<Option<String>, _>("withdrawn_on")),
            })
        })
        .collect();
    Ok(json!({ "minor": is_minor(pool, person_id).await?, "consents": consents }))
}

/// `GET /api/privacy/me/consents`.
async fn my_consents(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    Ok(Json(mine(&auth.db.pool, &user).await?))
}

/// `PUT /api/privacy/me/consents/{key}` – gives or withdraws an own consent; minors only see theirs.
async fn set_my_consent(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(key): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = session(&auth, &jar, &headers).await?;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        given: Option<bool>,
        version: Option<i64>,
        first_login: Option<bool>,
    }
    let input: Input = parse_body(body)?;
    let given = input.given.ok_or_else(|| invalid("given", "Invalid input: expected boolean"))?;
    if input.version.is_some_and(|v| v < 1) {
        return Err(invalid("version", "Too small: expected number to be >=1"));
    }
    let person_id = own_person(&user)?;
    let pool = &auth.db.pool;
    if is_minor(pool, &person_id).await? {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "privacy.consentMinor"));
    }
    let today = berlin_today();
    if given {
        let definition = catalog(pool)
            .await?
            .into_iter()
            .find(|c| c["key"] == key)
            .filter(applies)
            .ok_or_else(|| bad("privacy.consentNotApplicable"))?;
        let current = definition["version"].as_i64().unwrap_or(1);
        if input.version != Some(current) {
            return Err(stale(current, input.version.map(Value::from)));
        }
        let valid: i64 = sqlx::query_scalar(
            "select count(*)::bigint from privacy.consent where person_id = $1 and key = $2 and definition_version = $3 and withdrawn_on is null and superseded_on is null",
        )
        .bind(&person_id)
        .bind(&key)
        .bind(current as i32)
        .fetch_one(pool)
        .await?;
        if valid == 0 {
            let via = if input.first_login.unwrap_or(false) { "first-login" } else { "my-area" };
            give(pool, &user, &person_id, &definition, &today, via).await?;
        }
    } else {
        let actor = HistoryActor::from(&user);
        let mut tx = pool.begin().await?;
        let current: Vec<Uuid> = sqlx::query_scalar(
            "select id from privacy.consent where person_id = $1 and key = $2 and withdrawn_on is null and superseded_on is null for update",
        )
        .bind(&person_id)
        .bind(&key)
        .fetch_all(&mut *tx)
        .await?;
        for id in &current {
            let before = history::load_fields(&mut tx, CONSENT_ENTITY, *id, &[], &[]).await?.unwrap_or_default();
            sqlx::query("update privacy.consent set withdrawn_on = $2, withdrawn_via = 'my-area', withdrawn_by = $3 where id = $1")
                .bind(id)
                .bind(&today)
                .bind(user.id.to_string())
                .execute(&mut *tx)
                .await?;
            history::record_updated(&mut tx, &actor, CONSENT_ENTITY, *id, None, &before, &[]).await?;
        }
        tx.commit().await?;
        if !current.is_empty() {
            audit(
                pool,
                Some(&user.id.to_string()),
                user.impersonator_id().as_deref(),
                "privacy.consent-withdrawn",
                json!({ "personId": person_id, "key": key, "via": "my-area" }),
            )
            .await?;
        }
    }
    Ok(Json(mine(pool, &user).await?))
}

// ----- access reports -----

fn section_entries(blocks: &[PersonDataBlock]) -> usize {
    blocks.iter().fold(0, |sum, b| {
        sum + match b {
            PersonDataBlock::Text { .. } => 1,
            PersonDataBlock::Fields { rows, .. } => rows.len(),
            PersonDataBlock::Table { rows, .. } => rows.len(),
        }
    })
}

#[derive(Deserialize)]
struct PreviewQuery {
    #[serde(rename = "personId")]
    person_id: Option<String>,
    language: Option<String>,
}

/// Nest `GET /access-reports/preview`.
async fn preview_report(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<PreviewQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let person_id = q
        .person_id
        .filter(|id| is_uuid(id))
        .ok_or_else(|| ForgaError::bad_request("data.invalidPersonId"))?;
    let language = Language::parse(q.language.as_deref().unwrap_or("de"));
    let name_row = sqlx::query(
        r#"select first_name, last_name, anonymized_at is not null as anonymized from masterdata.person where id::text = $1"#,
    )
    .bind(&person_id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(|| not_found("data.unknownPerson"))?;
    if name_row.get::<bool, _>("anonymized") {
        return Err(conflict("privacy.personAnonymized"));
    }
    let person_name = format!(
        "{} {}",
        name_row.get::<String, _>("first_name"),
        name_row.get::<String, _>("last_name")
    );
    let own_user_ids: Vec<String> = sqlx::query_scalar(
        r#"select id::text from core."user" where person_id::text = $1"#,
    )
    .bind(&person_id)
    .fetch_all(&auth.db.pool)
    .await?;
    let ctx = create_describe_context(
        auth.db.pool.clone(),
        language,
        Utc::now(),
        person_id.clone(),
        person_name,
        own_user_ids,
    );
    let sections = describe_person(&auth.db.pool, &person_id, &ctx)
        .await
        .map_err(|e| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error").with_params(json!({ "error": e.to_string() })))?;
    let summary: Vec<Value> = sections
        .into_iter()
        .map(|s| {
            json!({
                "key": s.key,
                "title": s.title,
                "entries": section_entries(&s.blocks),
                "health": s.health,
            })
        })
        .collect();
    Ok(Json(json!(summary)))
}

#[derive(Deserialize)]
struct RedactBody {
    field: String,
    side: String,
    reason: String,
}

/// Nest `POST /privacy/history/:id/redact`.
async fn redact_history(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<StatusCode> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let input: RedactBody = parse_body(body)?;
    if !(1..=200).contains(&input.field.len()) {
        return Err(invalid("field", "Invalid string length"));
    }
    if input.side != "old" && input.side != "new" {
        return Err(invalid("side", "Invalid option"));
    }
    let reason = input.reason.trim();
    if reason.len() < 10 || reason.len() > 2000 {
        return Err(invalid("reason", "Invalid string length"));
    }

    let row = sqlx::query(
        r#"select id, entity, entity_id, parent_entity, parent_id, changes, redactions
           from core.history where id = $1"#,
    )
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(ForgaError::not_found)?;

    let entity: String = row
        .get::<Option<String>, _>("parent_entity")
        .unwrap_or_else(|| row.get("entity"));
    let entity_id: String = row
        .get::<Option<String>, _>("parent_id")
        .unwrap_or_else(|| row.get("entity_id"));
    let access = forga_core::history_api::check_access(&auth, &user, &entity, &entity_id).await?;
    if !access.allowed {
        return Err(ForgaError::not_found());
    }

    let mut changes: Value = row.get("changes");
    let change = changes
        .get(&input.field)
        .cloned()
        .ok_or_else(|| ForgaError::bad_request("history.unknownField"))?;
    let mut redactions: Value = row
        .get::<Option<Value>, _>("redactions")
        .unwrap_or_else(|| json!({}));
    if redactions
        .get(&input.field)
        .and_then(|f| f.get(&input.side))
        .is_some()
    {
        return Err(ForgaError::conflict("history.alreadyRedacted"));
    }
    let side_val = change.get(&input.side);
    if side_val.is_none()
        || side_val == Some(&Value::Null)
        || side_val.and_then(Value::as_str) == Some("")
    {
        return Err(ForgaError::bad_request("history.nothingToRedact"));
    }

    if let Some(obj) = changes.as_object_mut() {
        if let Some(field_change) = obj.get_mut(&input.field) {
            if let Some(fc) = field_change.as_object_mut() {
                fc.insert(input.side.clone(), Value::Null);
            }
        }
    }
    let meta = json!({
        "at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "by": user.id.to_string(),
        "reason": reason,
    });
    if let Some(obj) = redactions.as_object_mut() {
        let entry = obj.entry(input.field.clone()).or_insert_with(|| json!({}));
        if let Some(field_obj) = entry.as_object_mut() {
            field_obj.insert(input.side.clone(), meta);
        }
    }

    sqlx::query("update core.history set changes = $2, redactions = $3 where id = $1")
        .bind(id)
        .bind(&changes)
        .bind(&redactions)
        .execute(&auth.db.pool)
        .await?;

    audit(
        &auth.db.pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.history-redacted",
        json!({
            "entity": row.get::<String, _>("entity"),
            "entityId": row.get::<String, _>("entity_id"),
            "field": input.field,
            "side": input.side,
            "reason": reason,
        }),
    )
    .await?;
    Ok(StatusCode::OK)
}

const DOCUMENT_COLUMNS: &str = "id, person_id, third_party, language, include_json, status, error, size, created_at, \
    created_by, expires_at, deleted_at, handed_over_on, channel, downloaded_by_person_at, request_id";

/// `AccessReport` DTOs; `expired` is derived from the deletion and the expiry date, never stored.
async fn report_dtos(pool: &PgPool, rows: &[PgRow]) -> ApiResult<Vec<Value>> {
    let creators: Vec<String> = rows
        .iter()
        .filter_map(|d| d.get::<Option<String>, _>("created_by"))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let names: HashMap<String, String> = if creators.is_empty() {
        HashMap::new()
    } else {
        sqlx::query(r#"select id::text as id, display_name from core."user" where id::text = any($1)"#)
            .bind(&creators)
            .fetch_all(pool)
            .await?
            .into_iter()
            .map(|r| (r.get("id"), r.get("display_name")))
            .collect()
    };
    let now = Utc::now();
    Ok(rows
        .iter()
        .map(|d| {
            let expires_at: DateTime<Utc> = d.get("expires_at");
            let expired = d.get::<Option<DateTime<Utc>>, _>("deleted_at").is_some() || expires_at <= now;
            let status: String = d.get("status");
            let third_party: Option<Value> = d.get("third_party");
            json!({
                "id": d.get::<Uuid, _>("id").to_string(),
                "personId": d.get::<Option<String>, _>("person_id"),
                "thirdPartyName": third_party.and_then(|t| t.get("name").and_then(Value::as_str).map(str::to_string)),
                "language": d.get::<String, _>("language"),
                "includeJson": d.get::<bool, _>("include_json"),
                "status": if expired { "expired".to_string() } else { status },
                "error": d.get::<Option<String>, _>("error"),
                "createdAt": iso(d.get("created_at")),
                "createdBy": d.get::<Option<String>, _>("created_by").and_then(|u| names.get(&u).cloned()),
                "expiresAt": iso(expires_at),
                "handedOverOn": d.get::<Option<String>, _>("handed_over_on"),
                "channel": d.get::<Option<String>, _>("channel"),
                "downloadedByPersonAt": d.get::<Option<DateTime<Utc>>, _>("downloaded_by_person_at").map(iso),
                "requestId": d.get::<Option<String>, _>("request_id"),
                "size": d.get::<Option<i32>, _>("size"),
            })
        })
        .collect())
}

async fn report_row(pool: &PgPool, id: &str) -> ApiResult<PgRow> {
    let id = Uuid::parse_str(id).map_err(|_| ForgaError::not_found())?;
    sqlx::query(&format!("select {DOCUMENT_COLUMNS} from privacy.document where id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(ForgaError::not_found)
}

/// Access-report DTO for a document id (used by third-party create).
pub(crate) async fn report_dto_for(pool: &PgPool, id: Uuid) -> ApiResult<Value> {
    let row = report_row(pool, &id.to_string()).await?;
    Ok(report_dtos(pool, &[row]).await?.remove(0))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReportListQuery {
    person_id: Option<String>,
    request_id: Option<String>,
}

/// `GET /api/privacy/access-reports?personId=|requestId=`.
async fn list_reports(
    State(auth): State<AuthState>,
    jar: CookieJar, headers: HeaderMap,
    Query(query): Query<ReportListQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let pool = &auth.db.pool;
    let rows = if let Some(request_id) = query.request_id.filter(|r| is_uuid(r)) {
        sqlx::query(&format!("select {DOCUMENT_COLUMNS} from privacy.document where request_id = $1 order by created_at desc"))
            .bind(request_id)
            .fetch_all(pool)
            .await?
    } else {
        let person_id = query.person_id.filter(|p| is_uuid(p)).ok_or_else(|| bad("data.invalidPersonId"))?;
        sqlx::query(&format!("select {DOCUMENT_COLUMNS} from privacy.document where person_id = $1 order by created_at desc"))
            .bind(person_id)
            .fetch_all(pool)
            .await?
    };
    Ok(Json(Value::Array(report_dtos(pool, &rows).await?)))
}

/// `GET /api/privacy/access-reports/{id}`.
async fn get_report(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let row = report_row(&auth.db.pool, &id).await?;
    Ok(Json(report_dtos(&auth.db.pool, &[row]).await?.remove(0)))
}

fn secret_key(auth: &AuthState) -> ApiResult<[u8; 32]> {
    server_key(auth.config.secret_key.as_deref())
        .ok_or_else(|| ForgaError::new(StatusCode::SERVICE_UNAVAILABLE, "privacy.noSecretKey"))
}

/// `POST /api/privacy/access-reports` – creates the report in the background (`202`).
async fn create_report(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        person_id: String,
        language: Option<String>,
        include_json: Option<bool>,
        request_id: Option<String>,
    }
    let input: Input = parse_body(body)?;
    check_uuid("personId", &input.person_id)?;
    let language = input.language.unwrap_or_else(|| "de".into());
    if language != "de" && language != "en" {
        return Err(invalid("language", "Invalid option: expected one of \"de\"|\"en\""));
    }
    if let Some(r) = &input.request_id {
        check_uuid("requestId", r)?;
    }
    let include_json = input.include_json.unwrap_or(false);
    secret_key(&auth)?;
    let pool = &auth.db.pool;
    let person = sqlx::query("select anonymized_at is not null as anonymized from masterdata.person where id = $1")
        .bind(Uuid::parse_str(&input.person_id).map_err(|_| bad("data.unknownPerson"))?)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| not_found("data.unknownPerson"))?;
    if person.get::<bool, _>("anonymized") {
        return Err(conflict("privacy.personAnonymized"));
    }
    if let Some(request_id) = &input.request_id {
        // Only an access request of the same person can be answered by the report.
        let request = sqlx::query("select person_id, kind from privacy.request where id = $1")
            .bind(Uuid::parse_str(request_id).map_err(|_| bad("privacy.requestMismatch"))?)
            .fetch_optional(pool)
            .await?;
        let matches = request.is_some_and(|r| {
            r.get::<Option<String>, _>("person_id").as_deref() == Some(input.person_id.as_str())
                && r.get::<String, _>("kind") == "access"
        });
        if !matches {
            return Err(bad("privacy.requestMismatch"));
        }
    }
    let id = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"insert into privacy.document (id, kind, person_id, language, include_json, status, created_at, created_by, expires_at, request_id)
           values ($1, 'access-report', $2, $3, $4, 'pending', now(), $5, now() + make_interval(days => $6), $7)"#,
    )
    .bind(id)
    .bind(&input.person_id)
    .bind(&language)
    .bind(include_json)
    .bind(user.id.to_string())
    .bind(ACCESS_REPORT_DAYS as i32)
    .bind(&input.request_id)
    .execute(&mut *tx)
    .await?;
    if let Some(request_id) = &input.request_id {
        // `attachAccessReport`: the request (historized) links the document.
        let request = Uuid::parse_str(request_id).map_err(|_| bad("privacy.requestMismatch"))?;
        let before = history::load_fields(&mut tx, REQUEST_ENTITY, request, &[], &[]).await?.unwrap_or_default();
        sqlx::query("update privacy.request set access_report_document_id = $2 where id = $1")
            .bind(request)
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        if history::record_updated(&mut tx, &HistoryActor::from(&user), REQUEST_ENTITY, request, None, &before, &[]).await? {
            history::bump_version(&mut tx, REQUEST_ENTITY, request).await?;
        }
    }
    tx.commit().await?;
    let user_id = user.id.to_string();
    audit(
        pool,
        Some(&user_id),
        user.impersonator_id().as_deref(),
        "privacy.access-report-created",
        json!({
            "personId": input.person_id, "documentId": id.to_string(), "language": language,
            "includeJson": include_json, "requestId": input.request_id,
        }),
    )
    .await?;
    record_access(pool, &user, std::slice::from_ref(&input.person_id), ACCESS_REPORT_AREA).await;
    let row = report_row(pool, &id.to_string()).await?;
    let dto = report_dtos(pool, &[row]).await?.remove(0);

    let key = secret_key(&auth)?;
    let pool = pool.clone();
    tokio::spawn(async move {
        let _ = crate::access_report::generate(&pool, id, key).await;
    });
    Ok((StatusCode::ACCEPTED, Json(dto)))
}

/// The decrypted PDF of a report; `410 privacy.documentExpired` after the deletion, `409 privacy.documentNotReady`
/// before. `self_for`: the member's own person (report provided in "Mein Bereich").
async fn read_file(
    auth: &AuthState,
    user: &AuthedUser,
    id: &str,
    own: bool,
) -> ApiResult<(PgRow, Vec<u8>)> {
    let pool = &auth.db.pool;
    let id = Uuid::parse_str(id).map_err(|_| ForgaError::not_found())?;
    let row = sqlx::query(&format!("select {DOCUMENT_COLUMNS}, content from privacy.document where id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(ForgaError::not_found)?;
    let person_id: Option<String> = row.get("person_id");
    let channel: Option<String> = row.get("channel");
    if own && (person_id.is_none() || person_id != user.person_id || channel.as_deref() != Some("self-service")) {
        return Err(ForgaError::not_found());
    }
    let expires_at: DateTime<Utc> = row.get("expires_at");
    if row.get::<Option<DateTime<Utc>>, _>("deleted_at").is_some() || expires_at <= Utc::now() {
        return Err(ForgaError::new(StatusCode::GONE, "privacy.documentExpired"));
    }
    let content: Option<Vec<u8>> = row.get("content");
    let (status, content) = (row.get::<String, _>("status"), content);
    let Some(content) = content.filter(|_| status == "ready") else {
        return Err(conflict("privacy.documentNotReady"));
    };
    let pdf = decrypt_bytes(&content, &secret_key(auth)?).ok_or_else(|| conflict("privacy.documentUnreadable"))?;
    if own && row.get::<Option<DateTime<Utc>>, _>("downloaded_by_person_at").is_none() {
        sqlx::query("update privacy.document set downloaded_by_person_at = now() where id = $1")
            .bind(id)
            .execute(pool)
            .await?;
    }
    audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.access-report-downloaded",
        match &person_id {
            Some(p) => json!({ "personId": p, "documentId": id.to_string(), "by": if own { "person" } else { "administration" } }),
            None => json!({ "thirdParty": true, "documentId": id.to_string(), "by": if own { "person" } else { "administration" } }),
        },
    )
    .await?;
    if !own {
        if let Some(person_id) = &person_id {
            record_access(pool, user, std::slice::from_ref(person_id), ACCESS_REPORT_AREA).await;
        }
    }
    Ok((row, pdf))
}

/// File name without the name of the person (it may end up in download folders and logs).
fn file_name(created_at: DateTime<Utc>, language: &str) -> String {
    format!(
        "{}-{}.pdf",
        if language == "en" { "access-report" } else { "auskunft" },
        created_at.format("%Y-%m-%d")
    )
}

fn pdf_response(pdf: Vec<u8>, name: &str, inline: bool) -> Response {
    let mut response = Response::new(Body::from(pdf));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/pdf"));
    if let Ok(value) = HeaderValue::from_str(&format!("{}; filename=\"{name}\"", if inline { "inline" } else { "attachment" })) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// `GET /api/privacy/access-reports/{id}/file?inline=1`.
async fn report_file(
    State(auth): State<AuthState>,
    jar: CookieJar, headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let (row, pdf) = read_file(&auth, &user, &id, false).await?;
    let name = file_name(row.get("created_at"), &row.get::<String, _>("language"));
    Ok(pdf_response(pdf, &name, query.get("inline").map(String::as_str) == Some("1")))
}

/// `GET /api/privacy/me/access-reports/{id}/file`.
async fn my_report_file(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    let (row, pdf) = read_file(&auth, &user, &id, true).await?;
    let name = file_name(row.get("created_at"), &row.get::<String, _>("language"));
    Ok(pdf_response(pdf, &name, false))
}

/// `GET /api/privacy/me/access-reports` – reports provided to the member in "Mein Bereich" and not yet expired.
async fn my_reports(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let Some(person_id) = &user.person_id else { return Ok(Json(json!([]))) };
    let rows = sqlx::query(
        r#"select id, status, language, created_at, expires_at, handed_over_on from privacy.document
           where person_id = $1 and channel = 'self-service' and status in ('ready', 'pending')
             and deleted_at is null and expires_at > now()
           order by created_at desc"#,
    )
    .bind(person_id)
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(Json(Value::Array(
        rows.iter()
            .map(|d| {
                json!({
                    "id": d.get::<Uuid, _>("id").to_string(),
                    "status": d.get::<String, _>("status"),
                    "language": d.get::<String, _>("language"),
                    "createdAt": iso(d.get("created_at")),
                    "expiresAt": iso(d.get("expires_at")),
                    "providedOn": d.get::<Option<String>, _>("handed_over_on"),
                })
            })
            .collect(),
    )))
}

/// `POST /api/privacy/access-reports/{id}/hand-over` – records the handover; `self-service` provides the report in
/// "Mein Bereich" and notifies the person by e-mail (Nest `notifyReady`).
async fn hand_over(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        channel: Option<String>,
        date: Option<String>,
        close_request: Option<bool>,
    }
    let input: Input = parse_body(body)?;
    let channel = input.channel.ok_or_else(|| invalid("channel", "Invalid input: expected string"))?;
    if !["self-service", "in-person", "post"].contains(&channel.as_str()) {
        return Err(invalid("channel", "Invalid option: expected one of \"self-service\"|\"in-person\"|\"post\""));
    }
    if let Some(date) = &input.date {
        check_date("date", date)?;
    }
    let pool = &auth.db.pool;
    let document = report_row(pool, &id).await?;
    let expires_at: DateTime<Utc> = document.get("expires_at");
    if document.get::<Option<DateTime<Utc>>, _>("deleted_at").is_some() || expires_at <= Utc::now() {
        return Err(ForgaError::new(StatusCode::GONE, "privacy.documentExpired"));
    }
    if document.get::<String, _>("status") != "ready" {
        return Err(conflict("privacy.documentNotReady"));
    }
    let person_id: Option<String> = document.get("person_id");
    // A third party has no account: the report goes by post or in person.
    let account = match (&person_id, channel.as_str()) {
        (Some(person), "self-service") => {
            sqlx::query(
                r#"select id::text as id, display_name, email, language from core."user"
                   where person_id = $1 and active = true and technical = false limit 1"#,
            )
            .bind(person)
            .fetch_optional(pool)
            .await?
        }
        _ => None,
    };
    if channel == "self-service" && account.is_none() {
        return Err(bad("privacy.noAccount"));
    }
    let handed_over_on = input.date.unwrap_or_else(berlin_today);
    let document_id: Uuid = document.get("id");
    sqlx::query("update privacy.document set channel = $2, handed_over_on = $3, handed_over_by = $4 where id = $1")
        .bind(document_id)
        .bind(&channel)
        .bind(&handed_over_on)
        .bind(user.id.to_string())
        .execute(pool)
        .await?;
    audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.access-report-handed-over",
        match &person_id {
            Some(p) => json!({ "personId": p, "documentId": document_id.to_string(), "channel": channel }),
            None => json!({ "thirdParty": true, "documentId": document_id.to_string(), "channel": channel }),
        },
    )
    .await?;
    if input.close_request.unwrap_or(false) {
        if let Some(request_id) = document.get::<Option<String>, _>("request_id") {
            close_request_done(pool, &user, &request_id, &handed_over_on).await?;
        }
    }
    if let Some(account) = account {
        notify_access_report_ready(&auth, &account, expires_at).await;
    }
    let row = report_row(pool, &id).await?;
    Ok(Json(report_dtos(pool, &[row]).await?.remove(0)))
}

/// Nest `notifyReady`: only that the report is ready, never the report itself.
async fn notify_access_report_ready(auth: &AuthState, account: &PgRow, expires_at: DateTime<Utc>) {
    let Some(email) = account.get::<Option<String>, _>("email").filter(|e| !e.is_empty()) else {
        return;
    };
    let language = Language::parse(&account.get::<String, _>("language"));
    let display: String = account.get("display_name");
    let until = format_report_day(
        &expires_at.with_timezone(&chrono_tz::Europe::Berlin).format("%Y-%m-%d").to_string(),
        language,
    );
    let link = notifications::link(auth, "/me").await;
    let (subject, text) = if language == Language::En {
        (
            "Your access report is ready in f.orga".to_string(),
            format!(
                "Hello {display},\n\nyour access report is ready in f.orga. You can download it after logging in under \"My area\" until {until}."
            ),
        )
    } else {
        (
            "Ihre Auskunft liegt in f.orga bereit".to_string(),
            format!(
                "Guten Tag {display},\n\nIhre Auskunft liegt in f.orga bereit. Sie können sie nach der Anmeldung in „Mein Bereich“ bis zum {until} herunterladen."
            ),
        )
    };
    let text = match link {
        Some(url) => format!("{text}\n\n{url}"),
        None => text,
    };
    if let Err(error) = mail::send_mail(&auth.db.pool, &auth.config, &Mail::text(email, subject, text)).await {
        tracing::warn!(?error, "Notice about an access report failed");
    }
}

/// Deletes the files of expired reports; the rows stay as record of creation and handover (Nest `purgeExpired`).
/// Not scheduled by the Rust server yet.
pub async fn purge_expired_reports(pool: &PgPool) -> ApiResult<u64> {
    Ok(sqlx::query("update privacy.document set content = null, deleted_at = now() where expires_at <= now() and deleted_at is null")
        .execute(pool)
        .await?
        .rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_the_entries_of_a_section() {
        let blocks = vec![
            PersonDataBlock::Fields { title: None, rows: vec![("a".into(), "b".into())] },
            PersonDataBlock::Table { title: None, columns: vec!["a".into()], rows: vec![vec!["1".into()], vec!["2".into()]], summary: vec![] },
            PersonDataBlock::Text { title: None, text: "c".into() },
        ];
        assert_eq!(section_entries(&blocks), 4);
    }

    #[test]
    fn consent_keys() {
        assert!(key_is_valid("photos-public-relations"));
        assert!(!key_is_valid("a"));
        assert!(!key_is_valid("1abc"));
        assert!(!key_is_valid("Abc"));
    }

    #[test]
    fn definitions_get_defaults() {
        let d = normalize_definition(&json!({ "key": "x", "title": {}, "text": {} }));
        assert_eq!(d["version"], 1);
        assert_eq!(d["active"], true);
        assert!(!applies(&d));
        let reviewed = json!({ "active": true, "reviewedAt": "2026-01-01T00:00:00.000Z" });
        assert!(applies(&reviewed));
    }

    #[test]
    fn localized_text_is_trimmed_and_limited() {
        let ok = localized("title", Some(&json!({ "de": " A ", "en": "B" })), 1, 200, true).unwrap();
        assert_eq!(ok, json!({ "de": "A", "en": "B" }));
        assert!(localized("title", Some(&json!({ "de": "  ", "en": "B" })), 1, 200, true).is_err());
        assert_eq!(localized("purpose", None, 0, 1000, false).unwrap(), json!({ "de": "", "en": "" }));
    }

    #[test]
    fn report_file_name_has_no_person_name() {
        let at = DateTime::parse_from_rfc3339("2026-11-24T10:00:00Z").unwrap().with_timezone(&Utc);
        assert_eq!(file_name(at, "de"), "auskunft-2026-11-24.pdf");
        assert_eq!(file_name(at, "en"), "access-report-2026-11-24.pdf");
    }
}
