//! Breach helpers (Nest `BreachTools` / `BreachToolsController`): protocol export, export sources,
//! affected-person reconstruction and emergency lockdown.

use std::collections::{HashMap, HashSet};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::access::Grant;
use forga_core::auth::{AuthState, AuthedUser, SESSION_COOKIE};
use forga_core::documents::{self, StyledSheet};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_permission, require_user};
use forga_core::password::{generate_secret, hash_secret};
use forga_core::validate::{invalid, parse_body};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::write::{audit, authorize, bad, iso, is_uuid, not_found, PRIVACY_MANAGE};

const SOURCE_ACTIONS: &[&str] = &[
    "lists.exported",
    "data.exported",
    "data.person-exported",
    "privacy.access-report-created",
    "privacy.access-report-downloaded",
];
const PERSONS_READ: &str = "masterdata.persons.read";
const MAX_PROTOCOL_ROWS: i64 = 50_000;
const DEVICE_KEY_PREFIX: &str = "fit_";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/privacy/breach-tools/accounts", get(accounts))
        .route("/api/privacy/breach-tools/protocols", get(protocol_list))
        .route("/api/privacy/breach-tools/protocols.xlsx", get(protocol_export))
        .route("/api/privacy/breach-tools/sources", get(sources))
        .route("/api/privacy/breach-tools/affected", post(affected))
        .route("/api/privacy/breach-tools/lockdown", post(lockdown))
        .with_state(auth)
}

fn period_invalid() -> ForgaError {
    bad("privacy.periodInvalid")
}

fn filter_of(from: Option<&str>, to: Option<&str>, user_id: Option<&str>) -> ApiResult<ProtocolFilter> {
    let from = from.ok_or_else(period_invalid)?;
    let to = to.ok_or_else(period_invalid)?;
    if from.len() != 10 || to.len() != 10 || to < from {
        return Err(period_invalid());
    }
    if NaiveDate::parse_from_str(from, "%Y-%m-%d").is_err() || NaiveDate::parse_from_str(to, "%Y-%m-%d").is_err() {
        return Err(period_invalid());
    }
    if let Some(uid) = user_id {
        if !uid.is_empty() && !is_uuid(uid) {
            return Err(not_found("privacy.userUnknown"));
        }
    }
    Ok(ProtocolFilter {
        from: from.to_string(),
        to: to.to_string(),
        user_id: user_id.filter(|s| !s.is_empty()).map(str::to_string),
    })
}

struct ProtocolFilter {
    from: String,
    to: String,
    user_id: Option<String>,
}

fn berlin_day_start(day: &str) -> Option<DateTime<Utc>> {
    let d = NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    Berlin
        .from_local_datetime(&d.and_hms_opt(0, 0, 0)?)
        .single()
        .map(|dt| dt.with_timezone(&Utc))
}

fn berlin_day_after(day: &str) -> Option<DateTime<Utc>> {
    let d = NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()? + Duration::days(1);
    Berlin
        .from_local_datetime(&d.and_hms_opt(0, 0, 0)?)
        .single()
        .map(|dt| dt.with_timezone(&Utc))
}

pub(crate) fn berlin_date_time(instant: DateTime<Utc>, language: &str) -> String {
    let local = instant.with_timezone(&Berlin);
    if language == "en" {
        local.format("%d %b %Y, %H:%M").to_string()
    } else {
        local.format("%d.%m.%Y, %H:%M").to_string()
    }
}

fn audit_label(action: &str, language: &str) -> String {
    let (de, en) = match action {
        "lists.exported" => ("Liste exportiert", "List exported"),
        "data.exported" => ("Vollexport", "Full export"),
        "data.person-exported" => ("Auskunft zu einer Person", "Data access request"),
        "privacy.access-report-created" => ("Auskunft erstellt", "Access report created"),
        "privacy.access-report-downloaded" => ("Auskunft heruntergeladen", "Access report downloaded"),
        "auth.login" => ("Anmeldung", "Login"),
        "auth.impersonation-started" => ("Anmelden als anderer Benutzer", "Logged in as another user"),
        "tokens.created" => ("API-Token erzeugt", "API token created"),
        "tokens.revoked" => ("API-Token widerrufen", "API token revoked"),
        "imports.applied" => ("Import übernommen", "Import applied"),
        "imports.schedule-saved" => ("Import-Zeitplan gespeichert", "Import schedule saved"),
        "imports.schedule-removed" => ("Import-Zeitplan entfernt", "Import schedule removed"),
        "imports.saved-import-created" => ("Gespeicherter Import angelegt", "Saved import created"),
        "imports.saved-import-updated" => ("Gespeicherter Import geändert", "Saved import changed"),
        "imports.saved-import-removed" => ("Gespeicherter Import entfernt", "Saved import removed"),
        _ => (action, action),
    };
    if language == "en" {
        en.to_string()
    } else {
        de.to_string()
    }
}

fn area_label(area: &str, language: &str) -> String {
    let (de, en) = match area {
        "privacy.access-report" => ("Auskunft nach Art. 15", "Access report (Art. 15)"),
        "masterdata.persons.sensitive" => ("Sensible Personendaten", "Sensitive personal data"),
        "respiratory-protection.examinations" => ("Atemschutzuntersuchungen", "Breathing apparatus examinations"),
        _ => (area, area),
    };
    if language == "en" {
        en.to_string()
    } else {
        de.to_string()
    }
}

async fn user_names(pool: &PgPool, ids: &[String]) -> ApiResult<HashMap<String, String>> {
    let unique: Vec<String> = ids
        .iter()
        .filter(|id| is_uuid(id))
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if unique.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(r#"select id::text as id, display_name from core."user" where id::text = any($1)"#)
        .bind(&unique)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get::<String, _>("id"), r.get::<String, _>("display_name")))
        .collect())
}

async fn accounts(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let rows = sqlx::query(
        r#"select id::text as id, display_name, username, technical, active
           from core."user" order by display_name asc"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(Json(json!(rows
        .into_iter()
        .map(|r| json!({
            "id": r.get::<String, _>("id"),
            "displayName": r.get::<String, _>("display_name"),
            "username": r.get::<String, _>("username"),
            "technical": r.get::<bool, _>("technical"),
            "active": r.get::<bool, _>("active"),
        }))
        .collect::<Vec<_>>())))
}

async fn protocol_list(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    Ok(Json(json!([
        { "key": "core.audit", "title": { "de": "Audit-Log", "en": "Audit log" } },
        { "key": "privacy.access-log", "title": { "de": "Leseprotokoll", "en": "Read log" } },
    ])))
}

#[derive(Debug, Deserialize)]
struct ProtocolQuery {
    from: Option<String>,
    to: Option<String>,
    #[serde(rename = "userId")]
    user_id: Option<String>,
    #[serde(rename = "breachId")]
    breach_id: Option<String>,
    language: Option<String>,
}

async fn protocol_export(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<ProtocolQuery>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let filter = filter_of(q.from.as_deref(), q.to.as_deref(), q.user_id.as_deref())?;
    let language = if q.language.as_deref() == Some("en") { "en" } else { "de" };
    let workbook = protocol_workbook(&auth.db.pool, &filter, language).await?;
    let mut details = json!({ "from": filter.from, "to": filter.to });
    if let Some(uid) = &filter.user_id {
        details["targetId"] = json!(uid);
    }
    if let Some(bid) = q.breach_id.filter(|id| is_uuid(id)) {
        details["breachId"] = json!(bid);
    }
    audit(&auth.db.pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "privacy.breach-protocol-exported", details).await?;
    let name = if language == "en" {
        format!("protocols-{}-{}.xlsx", filter.from, filter.to)
    } else {
        format!("protokolle-{}-{}.xlsx", filter.from, filter.to)
    };
    Ok(documents::file_response(workbook, documents::XLSX_CONTENT_TYPE, &name, false))
}

async fn protocol_workbook(pool: &PgPool, filter: &ProtocolFilter, language: &str) -> ApiResult<Vec<u8>> {
    let names = if let Some(uid) = &filter.user_id {
        user_names(pool, &[uid.clone()]).await?
    } else {
        HashMap::new()
    };
    let user_label = filter
        .user_id
        .as_ref()
        .and_then(|id| names.get(id).cloned())
        .unwrap_or_default();
    let subtitle = if user_label.is_empty() {
        format!("{} – {}", filter.from, filter.to)
    } else {
        format!("{} – {} · {}", filter.from, filter.to, user_label)
    };

    let audit_sheet = audit_protocol_sheet(pool, filter, language, &subtitle).await?;
    let access_sheet = access_log_protocol_sheet(pool, filter, language, &subtitle).await?;
    documents::render_styled_workbook(&[audit_sheet, access_sheet]).map_err(|_| {
        ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "privacy.exportFailed")
    })
}

async fn audit_protocol_sheet(
    pool: &PgPool,
    filter: &ProtocolFilter,
    language: &str,
    subtitle: &str,
) -> ApiResult<StyledSheet> {
    let from = berlin_day_start(&filter.from).ok_or_else(period_invalid)?;
    let to = berlin_day_after(&filter.to).ok_or_else(period_invalid)?;
    let rows = sqlx::query(
        r#"select id, "timestamp", user_id, impersonator_id, action, details
           from core.audit
           where "timestamp" >= $1 and "timestamp" < $2
             and ($3::text is null or user_id = $3 or impersonator_id = $3)
           order by "timestamp" asc
           limit $4"#,
    )
    .bind(from)
    .bind(to)
    .bind(filter.user_id.as_deref())
    .bind(MAX_PROTOCOL_ROWS)
    .fetch_all(pool)
    .await?;
    let mut ids = Vec::new();
    for r in &rows {
        if let Some(u) = r.get::<Option<String>, _>("user_id") {
            ids.push(u);
        }
        if let Some(u) = r.get::<Option<String>, _>("impersonator_id") {
            ids.push(u);
        }
    }
    let names = user_names(pool, &ids).await?;
    let title = if language == "en" { "Audit log" } else { "Audit-Log" };
    let headers = if language == "en" {
        vec!["Time", "User", "Impersonated by", "Action", "Code", "Details"]
    } else {
        vec!["Zeitpunkt", "Benutzer", "Angemeldet als durch", "Vorgang", "Code", "Details"]
    };
    let data: Vec<Vec<String>> = rows
        .into_iter()
        .map(|r| {
            let uid = r.get::<Option<String>, _>("user_id");
            let iid = r.get::<Option<String>, _>("impersonator_id");
            let action: String = r.get("action");
            let details: Value = r.get("details");
            vec![
                berlin_date_time(r.get("timestamp"), language),
                uid.as_ref().map(|id| names.get(id).cloned().unwrap_or_else(|| id.clone())).unwrap_or_default(),
                iid.as_ref().map(|id| names.get(id).cloned().unwrap_or_else(|| id.clone())).unwrap_or_default(),
                audit_label(&action, language),
                action,
                details.to_string(),
            ]
        })
        .collect();
    Ok(StyledSheet {
        name: title.chars().take(31).collect(),
        title: title.to_string(),
        subtitle: subtitle.to_string(),
        headers: headers.into_iter().map(str::to_string).collect(),
        rows: data,
        widths: vec![18.0, 22.0, 22.0, 34.0, 30.0, 80.0],
        purpose: None,
        footer: None, numeric: Vec::new() })
}

async fn access_log_protocol_sheet(
    pool: &PgPool,
    filter: &ProtocolFilter,
    language: &str,
    subtitle: &str,
) -> ApiResult<StyledSheet> {
    let rows = sqlx::query(
        r#"select a.day, a.user_id, a.person_id, a.area, a.count, a.first_at, a.last_at,
                  u.display_name as user_name, p.last_name, p.first_name
           from privacy.access_log a
           left join core."user" u on u.id::text = a.user_id
           left join masterdata.person p on p.id::text = a.person_id
           where a.day >= $1 and a.day <= $2
             and ($3::text is null or a.user_id = $3)
           order by a.day asc, a.first_at asc
           limit $4"#,
    )
    .bind(&filter.from)
    .bind(&filter.to)
    .bind(filter.user_id.as_deref())
    .bind(2000_i64)
    .fetch_all(pool)
    .await?;
    let title = if language == "en" { "Read log" } else { "Leseprotokoll" };
    let headers = if language == "en" {
        vec!["Day", "User", "Person", "Area", "Accesses", "First access", "Last access"]
    } else {
        vec!["Tag", "Benutzer", "Person", "Bereich", "Zugriffe", "Erster Zugriff", "Letzter Zugriff"]
    };
    let all_persons = if language == "en" { "all persons" } else { "alle Personen" };
    let data: Vec<Vec<String>> = rows
        .into_iter()
        .map(|r| {
            let person_id: Option<String> = r.get("person_id");
            let person = match (
                person_id.as_ref(),
                r.get::<Option<String>, _>("last_name"),
                r.get::<Option<String>, _>("first_name"),
            ) {
                (Some(_), Some(last), Some(first)) => format!("{last}, {first}"),
                (Some(id), _, _) => id.clone(),
                _ => all_persons.to_string(),
            };
            let area: String = r.get("area");
            let user_name = r
                .get::<Option<String>, _>("user_name")
                .unwrap_or_else(|| r.get::<String, _>("user_id"));
            vec![
                r.get::<String, _>("day"),
                user_name,
                person,
                area_label(&area, language),
                r.get::<i32, _>("count").to_string(),
                berlin_date_time(r.get("first_at"), language),
                berlin_date_time(r.get("last_at"), language),
            ]
        })
        .collect();
    Ok(StyledSheet {
        name: title.chars().take(31).collect(),
        title: title.to_string(),
        subtitle: subtitle.to_string(),
        headers: headers.into_iter().map(str::to_string).collect(),
        rows: data,
        widths: vec![12.0, 22.0, 24.0, 30.0, 10.0, 18.0, 18.0],
        purpose: None,
        footer: None, numeric: Vec::new() })
}

async fn sources(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<ProtocolQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let filter = filter_of(q.from.as_deref(), q.to.as_deref(), q.user_id.as_deref())?;
    let from = berlin_day_start(&filter.from).ok_or_else(period_invalid)?;
    let to = berlin_day_after(&filter.to).ok_or_else(period_invalid)?;
    let rows = sqlx::query(
        r#"select id, "timestamp", user_id, action, details
           from core.audit
           where "timestamp" >= $1 and "timestamp" < $2
             and action = any($3)
             and ($4::text is null or user_id = $4 or impersonator_id = $4)
           order by "timestamp" desc
           limit 500"#,
    )
    .bind(from)
    .bind(to)
    .bind(SOURCE_ACTIONS)
    .bind(filter.user_id.as_deref())
    .fetch_all(&auth.db.pool)
    .await?;
    let ids: Vec<String> = rows
        .iter()
        .filter_map(|r| r.get::<Option<String>, _>("user_id"))
        .collect();
    let names = user_names(&auth.db.pool, &ids).await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let action: String = r.get("action");
            let details: Value = r.get("details");
            let uid = r.get::<Option<String>, _>("user_id");
            let persons = if let Some(arr) = details.get("personIds").and_then(Value::as_array) {
                Some(arr.len() as i64)
            } else if details.get("personId").and_then(Value::as_str).is_some() {
                Some(1)
            } else {
                None
            };
            let label = describe_source(&action, &details);
            json!({
                "auditId": r.get::<Uuid, _>("id").to_string(),
                "timestamp": iso(r.get("timestamp")),
                "action": action,
                "userId": uid,
                "userName": uid.as_ref().and_then(|id| names.get(id).cloned()),
                "label": label,
                "persons": persons,
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

fn describe_source(action: &str, details: &Value) -> Value {
    let base_de = audit_label(action, "de");
    let base_en = audit_label(action, "en");
    if action == "lists.exported" {
        let list_id = details.get("listId").and_then(Value::as_str).unwrap_or("");
        let format = details.get("format").and_then(Value::as_str).unwrap_or("");
        // Nest `ListRegistry.get(listId)?.definition.name`, fallback to the raw id.
        let (name_de, name_en) = forga_core::list_names::list_display_name(list_id)
            .unwrap_or((list_id, list_id));
        return json!({
            "de": format!("{base_de}: {name_de} ({format})"),
            "en": format!("{base_en}: {name_en} ({format})"),
        });
    }
    if action == "data.exported" {
        let module = details.get("module").and_then(Value::as_str).unwrap_or("");
        return json!({
            "de": format!("{base_de}: {module}"),
            "en": format!("{base_en}: {module}"),
        });
    }
    json!({ "de": base_de, "en": base_en })
}

async fn affected(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    #[derive(Deserialize)]
    #[serde(tag = "source", rename_all = "camelCase")]
    enum AffectedQuery {
        Audit {
            #[serde(rename = "auditId")]
            audit_id: String,
        },
        Account {
            #[serde(rename = "userId")]
            user_id: String,
        },
    }
    let query: AffectedQuery = parse_body(body)?;
    let pool = &auth.db.pool;
    let (ids, description, basis, audit_details) = match query {
        AffectedQuery::Audit { audit_id } => {
            if !is_uuid(&audit_id) {
                return Err(not_found("privacy.sourceUnknown"));
            }
            let entry = sqlx::query(
                r#"select id, "timestamp", user_id, action, details from core.audit where id = $1"#,
            )
            .bind(Uuid::parse_str(&audit_id).unwrap())
            .fetch_optional(pool)
            .await?
            .ok_or_else(|| not_found("privacy.sourceUnknown"))?;
            let action: String = entry.get("action");
            let details: Value = entry.get("details");
            let uid = entry.get::<Option<String>, _>("user_id");
            let names = user_names(pool, &uid.iter().cloned().collect::<Vec<_>>()).await?;
            let by = uid.as_ref().and_then(|id| names.get(id)).cloned().unwrap_or_default();
            let what = describe_source(&action, &details);
            let ts: DateTime<Utc> = entry.get("timestamp");
            let description = json!({
                "de": format!(
                    "{} am {}{}",
                    what["de"].as_str().unwrap_or(""),
                    berlin_date_time(ts, "de"),
                    if by.is_empty() { String::new() } else { format!(" durch {by}") }
                ),
                "en": format!(
                    "{} on {}{}",
                    what["en"].as_str().unwrap_or(""),
                    berlin_date_time(ts, "en"),
                    if by.is_empty() { String::new() } else { format!(" by {by}") }
                ),
            });
            let (ids, basis) = if action == "data.exported" {
                (all_person_ids(pool).await?, "current")
            } else if let Some(arr) = details.get("personIds").and_then(Value::as_array) {
                let ids: Vec<String> = arr.iter().filter_map(Value::as_str).map(str::to_string).collect();
                (ids, "recorded")
            } else if let Some(pid) = details.get("personId").and_then(Value::as_str) {
                (vec![pid.to_string()], "recorded")
            } else {
                return Err(bad("privacy.sourceWithoutPersons"));
            };
            (
                ids,
                description,
                basis,
                json!({ "source": "audit", "auditId": audit_id }),
            )
        }
        AffectedQuery::Account { user_id } => {
            if !is_uuid(&user_id) {
                return Err(not_found("privacy.userUnknown"));
            }
            let target = sqlx::query(
                r#"select id::text as id, display_name, technical from core."user" where id = $1"#,
            )
            .bind(Uuid::parse_str(&user_id).unwrap())
            .fetch_optional(pool)
            .await?
            .ok_or_else(|| not_found("privacy.userUnknown"))?;
            let technical: bool = target.get("technical");
            let display: String = target.get("display_name");
            let ids = readable_person_ids(pool, &auth, &user_id, technical).await?;
            let now = Utc::now();
            let description = json!({
                "de": format!(
                    "Personen, die das Konto „{display}“ lesen kann (Stand {})",
                    berlin_date_time(now, "de")
                ),
                "en": format!(
                    "Persons the account \"{display}\" can read (as of {})",
                    berlin_date_time(now, "en")
                ),
            });
            (
                ids,
                description,
                "current",
                json!({ "source": "account", "targetId": user_id }),
            )
        }
    };
    let persons = persons_by_ids(pool, &ids).await?;
    let mut details = audit_details;
    details["count"] = json!(persons.len());
    audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.breach-affected-determined",
        details,
    )
    .await?;
    Ok(Json(json!({
        "persons": persons,
        "description": description,
        "basis": basis,
    })))
}

async fn all_person_ids(pool: &PgPool) -> ApiResult<Vec<String>> {
    Ok(sqlx::query_scalar::<_, String>(r#"select id::text from masterdata.person"#)
        .fetch_all(pool)
        .await?)
}

async fn persons_by_ids(pool: &PgPool, ids: &[String]) -> ApiResult<Vec<Value>> {
    let unique: Vec<String> = ids
        .iter()
        .filter(|id| is_uuid(id))
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if unique.is_empty() {
        return Ok(vec![]);
    }
    let rows = sqlx::query(
        r#"select id::text as id, first_name, last_name from masterdata.person
           where id::text = any($1)
           order by last_name asc, first_name asc"#,
    )
    .bind(&unique)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<String, _>("id"),
                "firstName": r.get::<String, _>("first_name"),
                "lastName": r.get::<String, _>("last_name"),
            })
        })
        .collect())
}

/// Persons `masterdata.persons.read` can see for the target account (Nest OrganizationDirectory.readablePersonIds).
async fn readable_person_ids(pool: &PgPool, auth: &AuthState, user_id: &str, technical: bool) -> ApiResult<Vec<String>> {
    let grant = if technical {
        // Technical users: scopes of all tokens (also revoked) as brigade grants.
        let scopes: Vec<Value> = sqlx::query_scalar(r#"select scopes from core.api_token where user_id::text = $1"#)
            .bind(user_id)
            .fetch_all(pool)
            .await?;
        let mut set = HashSet::new();
        for scopes_val in scopes {
            if let Some(arr) = scopes_val.as_array() {
                for s in arr {
                    if let Some(scope) = s.as_str() {
                        set.insert(scope.to_string());
                    }
                }
            }
        }
        if !set.contains(PERSONS_READ) {
            return Ok(vec![]);
        }
        Grant::Brigade
    } else {
        let uid = Uuid::parse_str(user_id).map_err(|_| not_found("privacy.userUnknown"))?;
        let held = auth.held_permissions(uid).await?;
        match held.get(PERSONS_READ) {
            Some(Value::String(s)) if s == "brigade" => Grant::Brigade,
            Some(Value::Array(items)) => Grant::Departments(
                items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
            ),
            _ => return Ok(vec![]),
        }
    };

    let parents: HashMap<String, Option<String>> = sqlx::query(
        r#"select id::text as id, parent_id::text as parent_id from masterdata.department"#,
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| (r.get("id"), r.get("parent_id")))
    .collect();

    // Active memberships + left only if still listed — Nest includes all statuses with membership visibility.
    let rows = sqlx::query(
        r#"select p.id::text as id,
                  coalesce(
                    (select array_agg(distinct m.department_id::text)
                     from masterdata.membership m where m.person_id = p.id),
                    '{}'::text[]
                  ) as department_ids
           from masterdata.person p"#,
    )
    .fetch_all(pool)
    .await?;

    let mut out = Vec::new();
    for r in rows {
        let id: String = r.get("id");
        let depts: Vec<String> = r.get("department_ids");
        let ok = match &grant {
            Grant::Brigade => true,
            Grant::Departments(allowed) => depts.iter().any(|d| {
                let mut current = Some(d.clone());
                let mut seen = 0;
                while let Some(cid) = current {
                    if allowed.contains(&cid) {
                        return true;
                    }
                    seen += 1;
                    if seen > 64 {
                        return false;
                    }
                    current = parents.get(&cid).cloned().flatten();
                }
                false
            }),
        };
        if ok {
            out.push(id);
        }
    }
    Ok(out)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LockdownInput {
    reason: String,
    breach_id: Option<String>,
}

async fn lockdown(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    // Nest `@StepUp()`: when MFA is on, the session must be elevated.
    if auth.security_settings().await?.mfa_enabled && user.elevated_until.is_none() {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled));
    }
    let input: LockdownInput = parse_body(body)?;
    let reason = input.reason.trim();
    if reason.chars().count() < 10 || reason.chars().count() > 2000 {
        return Err(invalid("reason", "String must contain at least 10 character(s)"));
    }
    if let Some(bid) = &input.breach_id {
        if !bid.is_empty() && !is_uuid(bid) {
            return Err(invalid("breachId", "Invalid UUID"));
        }
    }
    let own_session = jar.get(SESSION_COOKIE).map(|c| hash_secret(c.value()));
    let pool = &auth.db.pool;

    let sessions = if let Some(own) = &own_session {
        sqlx::query("delete from core.session where id <> $1")
            .bind(own)
            .execute(pool)
            .await?
            .rows_affected()
    } else {
        sqlx::query("delete from core.session")
            .execute(pool)
            .await?
            .rows_affected()
    } as i64;

    let tokens = sqlx::query("update core.api_token set revoked_at = now() where revoked_at is null")
        .execute(pool)
        .await?
        .rows_affected() as i64;

    // Nest `LockdownRegistry.blockAll()`: info-terminal + personal access keys (summed as `devices`).
    let devices = block_info_terminal_keys(pool, &user).await? + block_personal_keys(pool, &user).await?;

    let mut details = json!({
        "reason": reason,
        "sessions": sessions,
        "tokens": tokens,
        "devices": devices,
    });
    if let Some(bid) = input.breach_id.filter(|s| !s.is_empty()) {
        details["breachId"] = json!(bid);
    }
    audit(pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "privacy.breach-lockdown", details).await?;
    Ok(Json(json!({ "sessions": sessions, "tokens": tokens, "devices": devices })))
}

const PERSONAL_KEY_PREFIX: &str = "fpa_";

async fn block_info_terminal_keys(pool: &PgPool, user: &AuthedUser) -> ApiResult<i64> {
    let terminals: Vec<Uuid> = sqlx::query_scalar(
        r#"select id from info_terminal.terminal where revoked_at is null"#,
    )
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default);
    if terminals.is_empty() {
        return Ok(0);
    }
    for id in &terminals {
        let key = format!("{DEVICE_KEY_PREFIX}{}", generate_secret());
        let _ = sqlx::query(
            r#"update info_terminal.terminal set key_hash = $2, key_prefix = '', key_encrypted = null where id = $1"#,
        )
        .bind(id)
        .bind(hash_secret(&key))
        .execute(pool)
        .await;
    }
    let _ = audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "info-terminal.keys-blocked",
        json!({ "count": terminals.len() }),
    )
    .await;
    Ok(terminals.len() as i64)
}

/// Nest personal `blockKeys`: revoke every active access link and wipe the encrypted key.
async fn block_personal_keys(pool: &PgPool, user: &AuthedUser) -> ApiResult<i64> {
    let links: Vec<Uuid> = sqlx::query_scalar(
        r#"select id from personal.access_link where revoked_at is null"#,
    )
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default);
    if links.is_empty() {
        return Ok(0);
    }
    for id in &links {
        let key = format!("{PERSONAL_KEY_PREFIX}{}", generate_secret());
        let _ = sqlx::query(
            r#"update personal.access_link
               set key_hash = $2, key_prefix = '', key_encrypted = null,
                   revoked_at = now(), revoked_by = 'lockdown'
               where id = $1"#,
        )
        .bind(id)
        .bind(hash_secret(&key))
        .execute(pool)
        .await;
    }
    let _ = audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "personal.keys-blocked",
        json!({ "count": links.len() }),
    )
    .await;
    Ok(links.len() as i64)
}
