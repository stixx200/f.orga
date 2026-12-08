//! Privacy HTTP routes (consents catalog + access-log reads; consent and access-report writes in `write`;
//! person restrictions / information in `person_privacy`; data breaches in `breaches`;
//! data-subject requests in `requests`; texts / notice / processing register in `texts` / `notice` / `register`).

mod access_report;
mod audit_references;
mod activities;
mod breach_tools;
mod breaches;
mod data_export;
mod notice;
mod person_data;
mod person_privacy;
mod register;
mod register_export;
mod requests;
mod texts;
mod third_parties;
mod write;

use forga_core::access_log;
use forga_core::auth::AuthState;
use forga_core::digest;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Utc};
use forga_core::error::ApiResult;
use forga_core::guard::{require_permission, require_user};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use write::PRIVACY_MANAGE;
const AUDIT_READ: &str = "core.audit.read";
const CONSENTS_PERMISSION: &str = "privacy.consents";
const RECTIFICATION_PERMISSION: &str = "masterdata.persons.write";
const OPEN_REQUEST_STATUSES: &[&str] = &["received", "in-review", "extended"];
/// Nest `ACCESS_REPORT_AREA`.
const ACCESS_REPORT_AREA: &str = "privacy.access-report";

/// Nest `AccessLog.registerArea` for the Art. 15 access report.
pub use audit_references::register_audit_references;

pub fn register_access_areas() {
    access_log::register_area(
        ACCESS_REPORT_AREA,
        "Auskunft nach Art. 15",
        "Access report (Art. 15)",
    );
}

/// Nest attachment access for privacy consents and requests.
pub fn register_attachments() {
    forga_core::attachments::register(
        "privacy.consent",
        |auth, user, id| Box::pin(attachment_consent_access(auth, user, id)),
        |auth, user, id| Box::pin(attachment_consent_access(auth, user, id)),
        None,
        false,
    );

    forga_core::attachments::register(
        "privacy.request",
        |auth, user, id| Box::pin(attachment_request_read(auth, user, id)),
        |auth, user, id| Box::pin(attachment_request_write(auth, user, id)),
        None,
        false,
    );
}

async fn attachment_consent_access(auth: AuthState, user: forga_core::auth::AuthedUser, id: String) -> bool {
    use forga_core::access::{can_in, grant, Grant};

    let Ok(uuid) = Uuid::parse_str(&id) else {
        return false;
    };
    let person_id: Option<String> =
        sqlx::query_scalar("select person_id::text from privacy.consent where id = $1")
            .bind(uuid)
            .fetch_optional(&auth.db.pool)
            .await
            .ok()
            .flatten();
    let Some(person_id) = person_id else {
        return false;
    };
    if grant(&user, PRIVACY_MANAGE).is_some() {
        return true;
    }
    match grant(&user, CONSENTS_PERMISSION) {
        None => false,
        Some(Grant::Brigade) => true,
        Some(Grant::Departments(_)) => {
            let depts = attachment_person_departments(&auth, &person_id).await;
            depts.iter().any(|d| can_in(&user, CONSENTS_PERMISSION, d))
        }
    }
}

async fn attachment_request_read(auth: AuthState, user: forga_core::auth::AuthedUser, id: String) -> bool {
    use forga_core::access::{grant, Grant};

    let Ok(uuid) = Uuid::parse_str(&id) else {
        return false;
    };
    let row = sqlx::query("select person_id, rectification from privacy.request where id = $1")
        .bind(uuid)
        .fetch_optional(&auth.db.pool)
        .await
        .ok()
        .flatten();
    let Some(row) = row else {
        return false;
    };
    if AuthState::can(&user, PRIVACY_MANAGE) {
        return true;
    }
    let person_id: Option<String> = row.get("person_id");
    if attachment_own_request(&user, person_id.as_deref()) {
        return true;
    }
    let rectification: Option<Value> = row.get("rectification");
    if rectification.is_none() {
        return false;
    }
    if grant(&user, PRIVACY_MANAGE).is_some() {
        return true;
    }
    let Some(pid) = person_id else {
        return false;
    };
    match grant(&user, RECTIFICATION_PERMISSION) {
        Some(Grant::Brigade) => true,
        Some(Grant::Departments(ids)) => {
            let depts = attachment_person_departments(&auth, &pid).await;
            depts.iter().any(|d| ids.contains(d))
        }
        None => false,
    }
}

async fn attachment_request_write(auth: AuthState, user: forga_core::auth::AuthedUser, id: String) -> bool {
    let Ok(uuid) = Uuid::parse_str(&id) else {
        return false;
    };
    let row = sqlx::query("select person_id, status from privacy.request where id = $1")
        .bind(uuid)
        .fetch_optional(&auth.db.pool)
        .await
        .ok()
        .flatten();
    let Some(row) = row else {
        return false;
    };
    if AuthState::can(&user, PRIVACY_MANAGE) {
        return true;
    }
    let person_id: Option<String> = row.get("person_id");
    let status: String = row.get("status");
    attachment_own_request(&user, person_id.as_deref()) && OPEN_REQUEST_STATUSES.contains(&status.as_str())
}

fn attachment_own_request(user: &forga_core::auth::AuthedUser, person_id: Option<&str>) -> bool {
    user.impersonator.is_none()
        && !user.via_token
        && user.person_id.as_deref() == person_id
        && person_id.is_some()
}

async fn attachment_person_departments(auth: &AuthState, person_id: &str) -> Vec<String> {
    let Ok(uuid) = Uuid::parse_str(person_id) else {
        return Vec::new();
    };
    sqlx::query_scalar(
        r#"select coalesce((select array_agg(distinct m.department_id::text) from masterdata.membership m
                            where m.person_id = p.id and m."from" <= current_date
                              and (m."to" is null or m."to" >= current_date)), '{}')
           from masterdata.person p where p.id = $1"#,
    )
    .bind(uuid)
    .fetch_optional(&auth.db.pool)
    .await
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// Nest `PrivacyRegister.onApplicationBootstrap`: move legacy `privacy.recipients` into the register.
pub async fn migrate_legacy_recipients(pool: &sqlx::PgPool) -> forga_core::ApiResult<u64> {
    register::migrate_legacy_recipients(pool).await
}

/// Nest privacy history permissions.
pub fn register_history() {
    use forga_core::history_api::{self, HistoryAccess};

    const PRIVACY: &str = "privacy.manage";
    history_api::register_permission("privacy.request", PRIVACY);
    history_api::register_permission("privacy.notice", PRIVACY);
    history_api::register_permission("privacy.breach", PRIVACY);
    history_api::register_permission("privacy.restriction", PRIVACY);
    history_api::register_permission("privacy.information", PRIVACY);
    history_api::register("privacy.consent", |auth, user, id| async move {
        // Nest: `privacy.manage`, or `privacy.consents` with mayRecord for a department of the person.
        Ok(HistoryAccess {
            allowed: attachment_consent_access(auth, user, id).await,
            hidden_fields: vec![],
        })
    });
}

/// Registers privacy digest deadlines (requests/rectifications, open breaches, restriction ends).
pub fn register_digest() {
    digest::register_deadline_provider("privacy", "privacy.requests", |db, _as_of| async move {
        requests::deadlines(db).await
    });
    digest::register_deadline_provider("privacy", "privacy.breaches", |db, _as_of| async move {
        breaches::deadlines(db).await
    });
    digest::register_deadline_provider("privacy", "privacy.restrictions", |db, _as_of| async move {
        person_privacy::deadlines(db).await
    });
}

/// Registers privacy `describePerson` / erasure handlers.
pub fn register_person_data() {
    person_data::register_person_data();
}

/// Nest `ExportRegistry.register('privacy', …)`.
pub fn register_export() {
    data_export::register_export();
}

/// Nest `PrivacyNoticeService.onModuleInit`: republish when brigade / contacts / texts change.
pub fn register_notice_hooks() {
    notice::register_settings_hooks();
}

/// Nest onboarding provider: controller/DPO contacts and reviewed text blocks (settings nav has
/// `onboarding: false`, so these replace the generic `module:privacy` step).
pub fn register_onboarding() {
    forga_core::onboarding::register_provider("privacy", |auth| async move {
        let contacts = match notice::privacy_contacts(&auth.db.pool).await {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let texts = match notice::privacy_texts(&auth.db.pool).await {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let controller_name = contacts
            .pointer("/controller/name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let dpo_name = contacts
            .pointer("/dpo/name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let texts_done = notice::TEXT_KEYS.iter().all(|key| {
            texts
                .get(*key)
                .and_then(|b| b.get("reviewedAt"))
                .map(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
                .unwrap_or(false)
        });
        vec![
            json!({
                "key": "privacyContacts",
                "done": !controller_name.is_empty() && !dpo_name.is_empty(),
                "to": "/privacy/settings?tab=contacts",
                "label": {
                    "de": "Datenschutz: Verantwortlichen und Datenschutzbeauftragten eintragen",
                    "en": "Data protection: enter controller and data protection officer"
                }
            }),
            json!({
                "key": "privacyTexts",
                "done": texts_done,
                "to": "/privacy/settings?tab=texts",
                "label": {
                    "de": "Datenschutztexte prüfen (Vorlagen mit dem Datenschutzbeauftragten der Gemeinde abstimmen)",
                    "en": "Review the data protection texts (agree the templates with the data protection officer of the municipality)"
                }
            }),
        ]
    });
}

/// `GET /api/privacy/test-access-sections?personId=…&language=de|en`: every string of the readable access report
/// (what the PDF shows) per section, and `POST /api/privacy/test-third-party-sections` `{ name, refs }` for the report
/// about a third party, for integration tests. Only with `FORGA_MAIL_TRANSPORT=memory`, no sign-in.
fn test_routes(auth: AuthState) -> Router {
    use forga_core::person_data::{create_describe_context, describe_person, Language};
    #[derive(Deserialize)]
    struct SectionsQuery {
        #[serde(rename = "personId")]
        person_id: String,
        language: Option<String>,
    }
    if !forga_core::mail::memory_transport() {
        return Router::new();
    }
    async fn sections(State(auth): State<AuthState>, Query(q): Query<SectionsQuery>) -> ApiResult<Json<Value>> {
        let name: String = sqlx::query_scalar(r#"select first_name || ' ' || last_name from masterdata.person where id::text = $1"#)
            .bind(&q.person_id)
            .fetch_optional(&auth.db.pool)
            .await?
            .unwrap_or_default();
        let own: Vec<String> = sqlx::query_scalar(r#"select id::text from core."user" where person_id::text = $1"#)
            .bind(&q.person_id)
            .fetch_all(&auth.db.pool)
            .await?;
        let language = Language::parse(q.language.as_deref().unwrap_or("de"));
        let ctx = create_describe_context(auth.db.pool.clone(), language, Utc::now(), q.person_id.clone(), name, own);
        let internal = |e: &dyn std::fmt::Display| {
            forga_core::error::ForgaError::new(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal.error")
                .with_params(json!({ "error": e.to_string() }))
        };
        let mut sections = describe_person(&auth.db.pool, &q.person_id, &ctx).await.map_err(|e| internal(&e))?;
        // The change protocol of the report (what the PDF shows after the sections of the modules).
        let (protocol, _origins) = access_report::history_protocol(&sections, &ctx, &auth.db.pool).await.map_err(|e| internal(&e))?;
        sections.extend(protocol);
        Ok(Json(section_summaries(sections)))
    }
    #[derive(Deserialize)]
    struct ThirdPartyBody {
        name: String,
        refs: Vec<ThirdPartyRef>,
    }
    #[derive(Deserialize)]
    struct ThirdPartyRef {
        source: String,
        id: String,
    }
    async fn third_party_sections(State(auth): State<AuthState>, Json(body): Json<ThirdPartyBody>) -> ApiResult<Json<Value>> {
        let refs: Vec<(String, String)> = body.refs.into_iter().map(|r| (r.source, r.id)).collect();
        let ctx = create_describe_context(auth.db.pool.clone(), Language::parse("de"), Utc::now(), String::new(), body.name, vec![]);
        let sections = forga_core::third_party::describe(&auth.db.pool, &refs, &ctx).await?;
        Ok(Json(section_summaries(sections)))
    }
    Router::new()
        .route("/api/privacy/test-access-sections", get(sections))
        .route("/api/privacy/test-third-party-sections", axum::routing::post(third_party_sections))
        .with_state(auth)
}

/// Key, title, health flag and every string of the sections (for the integration tests).
fn section_summaries(sections: Vec<forga_core::person_data::PersonDataSection>) -> Value {
    use forga_core::person_data::PersonDataBlock;
    Value::Array(
        sections
            .into_iter()
            .map(|s| {
                let mut texts = vec![s.title.clone()];
                texts.extend(s.categories.iter().cloned());
                for block in &s.blocks {
                    match block {
                        PersonDataBlock::Fields { title, rows } => {
                            texts.push(title.clone().unwrap_or_default());
                            for (label, value) in rows {
                                texts.push(label.clone());
                                texts.push(value.clone());
                            }
                        }
                        PersonDataBlock::Table { title, columns, rows, summary } => {
                            texts.push(title.clone().unwrap_or_default());
                            texts.extend(columns.iter().cloned());
                            texts.extend(rows.iter().flatten().cloned());
                            texts.extend(summary.iter().cloned());
                        }
                        PersonDataBlock::Text { title, text } => {
                            texts.push(title.clone().unwrap_or_default());
                            texts.push(text.clone());
                        }
                    }
                }
                json!({ "key": s.key, "title": s.title, "health": s.health, "texts": texts })
            })
            .collect(),
    )
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/privacy/consents", get(consents_catalog))
        .route("/api/privacy/access-log", get(access_log))
        .route("/api/privacy/access-log/filters", get(access_log_filters))
        .with_state(auth.clone())
        .merge(test_routes(auth.clone()))
        .merge(write::routes(auth.clone()))
        .merge(person_privacy::routes(auth.clone()))
        .merge(breaches::routes(auth.clone()))
        .merge(breach_tools::routes(auth.clone()))
        .merge(requests::routes(auth.clone()))
        .merge(texts::routes(auth.clone()))
        .merge(notice::routes(auth.clone()))
        .merge(register::routes(auth.clone()))
        .merge(third_parties::routes(auth))
}

fn iso(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

async fn consents_catalog(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    Ok(Json(write::catalog_dto(&auth.db.pool).await?))
}

#[derive(Debug, Deserialize)]
struct AccessLogQuery {
    from: Option<String>,
    to: Option<String>,
    #[serde(rename = "userId")]
    user_id: Option<String>,
    #[serde(rename = "personId")]
    person_id: Option<String>,
    area: Option<String>,
    limit: Option<i64>,
}

async fn access_log(
    State(auth): State<AuthState>,
    jar: CookieJar, headers: HeaderMap,
    Query(q): Query<AccessLogQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, AUDIT_READ).await?;
    let limit = q.limit.unwrap_or(500).clamp(1, 2000);
    let rows = sqlx::query(
        r#"select a.id, a.user_id, a.person_id, a.area, a.day, a.count, a.first_at, a.last_at,
                  u.display_name as user_name,
                  p.last_name, p.first_name
           from privacy.access_log a
           left join core."user" u on u.id::text = a.user_id
           left join masterdata.person p on p.id::text = a.person_id
           where ($1::text is null or a.day >= $1)
             and ($2::text is null or a.day <= $2)
             and ($3::text is null or a.user_id = $3)
             and ($4::text is null or a.person_id = $4)
             and ($5::text is null or a.area = $5)
           order by a.day desc, a.last_at desc
           limit $6"#,
    )
    .bind(q.from.as_deref())
    .bind(q.to.as_deref())
    .bind(q.user_id.as_deref())
    .bind(q.person_id.as_deref())
    .bind(q.area.as_deref())
    .bind(limit)
    .fetch_all(&auth.db.pool)
    .await?;

    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let person_id: Option<String> = r.get("person_id");
            let person_name = match (
                person_id.as_ref(),
                r.get::<Option<String>, _>("last_name"),
                r.get::<Option<String>, _>("first_name"),
            ) {
                (Some(_), Some(last), Some(first)) => Some(format!("{last}, {first}")),
                _ => None,
            };
            let area: String = r.get("area");
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "userId": r.get::<String, _>("user_id"),
                "userName": r.get::<Option<String>, _>("user_name"),
                "personId": person_id,
                "personName": person_name,
                "area": area,
                "areaLabel": access_log::area_label(&area),
                "day": r.get::<String, _>("day"),
                "count": r.get::<i32, _>("count"),
                "firstAt": iso(r.get("first_at")),
                "lastAt": iso(r.get("last_at")),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

async fn access_log_filters(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, AUDIT_READ).await?;
    let users = sqlx::query(
        r#"select distinct a.user_id, u.display_name
           from privacy.access_log a
           join core."user" u on u.id::text = a.user_id
           order by u.display_name"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let logged_areas = sqlx::query_scalar::<_, String>(
        r#"select distinct area from privacy.access_log order by area"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let mut area_keys: std::collections::BTreeSet<String> = logged_areas.into_iter().collect();
    for key in access_log::area_keys() {
        area_keys.insert(key);
    }
    let areas: Vec<Value> = area_keys
        .into_iter()
        .map(|key| {
            json!({
                "key": key,
                "label": access_log::area_label(&key),
            })
        })
        .collect();

    Ok(Json(json!({
        "users": users.into_iter().map(|r| json!({
            "id": r.get::<String, _>("user_id"),
            "name": r.get::<String, _>("display_name"),
        })).collect::<Vec<_>>(),
        "areas": areas,
    })))
}

pub use write::purge_expired_reports;

#[cfg(test)]
mod router_tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use forga_core::auth::AuthState;
    use forga_core::{Config, Db};

    /// Building the router panics when two routes overlap (e.g. a read and a write handler of one path).
    #[tokio::test]
    async fn router_builds() {
        let pool = sqlx::PgPool::connect_lazy("postgres://forga:forga@127.0.0.1:1/forga").expect("lazy pool");
        let auth = AuthState {
            db: Db { pool },
            config: Arc::new(Config {
                database_url: String::new(),
                stage: "test".into(),
                public_url: None,
                trust_proxy: None,
                secure_cookies: false,
                secret_key: None,
                setup_token: None,
                listen: String::new(),
                rust_modules: HashSet::new(),
                login_lock: false,
            }),
        };
        let _ = super::routes(auth);
    }
}
