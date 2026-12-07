//! Processing register (Nest `PrivacyRegister` / `PrivacyRegisterController`): municipality part in setting
//! `privacy.activities`, activity/recipient options, general recipients, PDF/XLSX export.
//!
//! Activities come from Nest `CORE_ACTIVITIES` + module manifests (`activities.rs`); inactive modules are
//! filtered via `core.module`. Processors / technical measures / localized retention texts via
//! `forga_core::register_meta`. Legacy `privacy.recipients` migrates on bootstrap (and again on register read).

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::Utc;
use forga_core::access::assert_version;
use forga_core::auth::AuthState;
use forga_core::documents;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_permission, require_user};
use forga_core::register_meta::{self, MeasureContext};
use forga_core::validate::{berlin_today, invalid, parse_body, text};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sqlx::PgPool;

use crate::activities::{KnownActivity, KNOWN_ACTIVITIES};
use crate::notice::privacy_contacts;
use crate::write::{audit, authorize, iso, not_found, save_setting, setting_value, PRIVACY_MANAGE};

const SECTION: &str = "privacy.activities";
const LEGACY_RECIPIENTS: &str = "privacy.recipients";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/privacy/register", get(get_register))
        .route("/api/privacy/register/activities", get(activity_options))
        .route("/api/privacy/register/recipients", get(recipient_options).put(change_general))
        .route("/api/privacy/register/activities/{key}", put(change_activity))
        .route("/api/privacy/register/activities/{key}/review", post(review_activity))
        .route("/api/privacy/register/export/{format}", get(export))
        .with_state(auth)
}

async fn inactive_module_ids(pool: &PgPool) -> ApiResult<std::collections::HashSet<String>> {
    Ok(sqlx::query_scalar::<_, String>(r#"select id from core.module where not active"#)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect())
}

/// Active activities: non-core modules that are not inactive, then core (Nest load order / core last).
async fn active_activities(pool: &PgPool) -> ApiResult<Vec<&'static KnownActivity>> {
    let inactive = inactive_module_ids(pool).await?;
    let mut out: Vec<&'static KnownActivity> = KNOWN_ACTIVITIES
        .iter()
        .filter(|a| a.module_id != "core" && !inactive.contains(a.module_id))
        .collect();
    // Module load order of Nest (stable: several activities of one module keep their order).
    const ORDER: [&str; 16] = [
        "core", "masterdata", "incidents", "training", "respiratory-protection", "compensation", "equipment",
        "cost-recovery", "promotions", "clothing", "duty-officer", "info-terminal", "mp-feuer", "backup", "privacy",
        "personal",
    ];
    out.sort_by_key(|a| ORDER.iter().position(|m| *m == a.module_id).unwrap_or(ORDER.len()));
    out.extend(KNOWN_ACTIVITIES.iter().filter(|a| a.module_id == "core"));
    Ok(out)
}

fn known_activity_json(a: &KnownActivity) -> Value {
    a.to_json()
}

fn empty_record() -> Value {
    json!({
        "legalBasis": "",
        "recipients": [],
        "thirdCountry": "",
        "remarks": "",
        "version": 1,
        "changedAt": null,
        "changedBy": null,
        "reviewedAt": null,
        "reviewedBy": null,
    })
}

fn normalize_recipient(raw: &Value) -> Option<Value> {
    let id = raw.get("id").and_then(Value::as_str)?.trim();
    let name = raw.get("name").and_then(Value::as_str)?.trim();
    if id.is_empty() || id.chars().count() > 100 || name.is_empty() || name.chars().count() > 200 {
        return None;
    }
    let note = raw
        .get("note")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .chars()
        .take(500)
        .collect::<String>();
    Some(json!({ "id": id, "name": name, "note": note }))
}

fn normalize_record(raw: Option<&Value>) -> Value {
    let mut base = empty_record();
    let Some(Value::Object(map)) = raw.map(|v| v.clone()) else {
        return base;
    };
    if let Some(obj) = base.as_object_mut() {
        if let Some(v) = map.get("legalBasis").and_then(Value::as_str) {
            obj.insert("legalBasis".into(), json!(v.trim().chars().take(2000).collect::<String>()));
        }
        if let Some(v) = map.get("thirdCountry").and_then(Value::as_str) {
            obj.insert("thirdCountry".into(), json!(v.trim().chars().take(1000).collect::<String>()));
        }
        if let Some(v) = map.get("remarks").and_then(Value::as_str) {
            obj.insert("remarks".into(), json!(v.trim().chars().take(5000).collect::<String>()));
        }
        if let Some(v) = map.get("version").and_then(Value::as_i64) {
            obj.insert("version".into(), json!(v.max(1)));
        }
        for field in ["changedAt", "changedBy", "reviewedAt", "reviewedBy"] {
            if let Some(v) = map.get(field) {
                obj.insert(field.into(), v.clone());
            }
        }
        if let Some(arr) = map.get("recipients").and_then(Value::as_array) {
            let recipients: Vec<Value> = arr.iter().filter_map(normalize_recipient).take(50).collect();
            obj.insert("recipients".into(), json!(recipients));
        }
    }
    base
}

async fn stored(pool: &PgPool) -> ApiResult<Value> {
    let raw = setting_value(pool, SECTION).await?;
    let activities = raw
        .get("activities")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), normalize_record(Some(v))))
                .collect::<Map<_, _>>()
        })
        .unwrap_or_default();
    let general = raw
        .get("general")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(normalize_recipient).take(50).collect::<Vec<_>>())
        .unwrap_or_default();
    Ok(json!({ "activities": activities, "general": general }))
}

/// Nest `PrivacyRegister.onApplicationBootstrap` / `migrateLegacyRecipients`.
pub async fn migrate_legacy_recipients(pool: &PgPool) -> ApiResult<u64> {
    migrate_legacy(pool).await
}

async fn migrate_legacy(pool: &PgPool) -> ApiResult<u64> {
    let legacy: Option<Value> =
        sqlx::query_scalar("select value from core.setting where section = $1")
            .bind(LEGACY_RECIPIENTS)
            .fetch_optional(pool)
            .await?;
    let Some(legacy) = legacy else {
        return Ok(0);
    };
    let entries = legacy
        .get("recipients")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let valid: Vec<Value> = entries.iter().filter_map(normalize_recipient).collect();
    let mut current = stored(pool).await?;
    let general = current
        .get_mut("general")
        .and_then(Value::as_array_mut)
        .expect("general array");
    let existing: Vec<String> = general
        .iter()
        .filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    let mut added = 0u64;
    for r in valid {
        let id = r.get("id").and_then(Value::as_str).unwrap_or("");
        if !existing.iter().any(|e| e == id) && general.len() < 50 {
            general.push(r);
            added += 1;
        }
    }
    // Persist without a user actor (Nest audit with null user).
    sqlx::query(
        r#"insert into core.setting (section, value, version) values ($1, $2, 1)
           on conflict (section) do update set value = excluded.value, version = core.setting.version + 1"#,
    )
    .bind(SECTION)
    .bind(&current)
    .execute(pool)
    .await?;
    sqlx::query("delete from core.setting where section = $1")
        .bind(LEGACY_RECIPIENTS)
        .execute(pool)
        .await?;
    audit(
        pool,
        None,
        None,
        "privacy.recipients-migrated",
        json!({ "count": added }),
    )
    .await?;
    Ok(added)
}

async fn measure_context(auth: &AuthState, headers: &HeaderMap) -> MeasureContext {
    // Nest `RegisterController.context`: `req.secure`, the address from the setting `brigade.publicUrl` (otherwise
    // FORGA_PUBLIC_URL) and the cookie policy.
    let https = forga_core::onboarding::request_secure(auth, headers);
    let public_url_https = forga_core::onboarding::public_url(auth).await.to_ascii_lowercase().starts_with("https://");
    MeasureContext {
        stage: auth.config.stage.clone(),
        https,
        public_url_https,
        secure_cookies: auth.config.secure_cookies || https || public_url_https,
    }
}

async fn build_register(pool: &PgPool, context: MeasureContext) -> ApiResult<Value> {
    migrate_legacy(pool).await?;
    let stored = stored(pool).await?;
    let contacts = privacy_contacts(pool).await?;
    let inactive = inactive_module_ids(pool).await?;
    let processors = register_meta::collect_processors(pool, &inactive).await?;
    let tokens = register_meta::token_recipients(pool).await?;
    let retention = register_meta::retention_localized(pool).await?;
    let activities_map = stored.get("activities").cloned().unwrap_or(json!({}));
    let mut activities = Vec::new();
    for known in active_activities(pool).await? {
        let key = known.key;
        let record = normalize_record(activities_map.get(key));
        let mut recipients = Vec::new();
        for (index, name) in known.recipients.iter().enumerate() {
            recipients.push(json!({
                "id": format!("module:{key}:{index}"),
                "name": name.json(),
                "note": "",
                "source": "module",
            }));
        }
        for (module, recipient) in &tokens {
            if module == known.module_id {
                recipients.push(recipient.clone());
            }
        }
        if let Some(arr) = record.get("recipients").and_then(Value::as_array) {
            for r in arr {
                recipients.push(json!({
                    "id": r.get("id"),
                    "name": { "de": r.get("name"), "en": r.get("name") },
                    "note": r.get("note").and_then(Value::as_str).unwrap_or(""),
                    "source": "municipality",
                }));
            }
        }
        // Notifications by e-mail and the municipal sign-in concern the user accounts.
        if key == "core.accounts" {
            recipients.extend(processors.clone());
        }
        let retention_keys: Vec<String> = known.retention_keys.iter().map(|k| (*k).to_string()).collect();
        let dto = known_activity_json(known);
        activities.push(json!({
            "key": key,
            "module": dto.get("module"),
            "name": dto.get("name"),
            "purpose": dto.get("purpose"),
            "subjects": dto.get("subjects"),
            "categories": dto.get("categories"),
            "health": known.health,
            "healthNote": dto.get("healthNote"),
            "legalBasisHint": dto.get("legalBasisHint"),
            "thirdParties": known.third_parties,
            "recipients": recipients,
            "retention": retention(&retention_keys),
            "record": record,
        }));
    }
    let measures = register_meta::collect_measures(pool, context, &inactive).await?;
    Ok(json!({
        "controller": contacts.get("controller"),
        "dpo": contacts.get("dpo"),
        "activities": activities,
        "general": stored.get("general").cloned().unwrap_or(json!([])),
        "processors": processors,
        "measures": measures,
        "generatedAt": iso(Utc::now()),
    }))
}

pub(crate) async fn is_active_key(pool: &PgPool, key: &str) -> ApiResult<bool> {
    Ok(active_activities(pool).await?.iter().any(|a| a.key == key))
}

/// Localized activity name from the known register (Nest `activityName`), or `None` if unknown.
pub(crate) fn activity_name_for(key: Option<&str>, language: &str) -> Option<String> {
    let key = key?;
    KNOWN_ACTIVITIES.iter().find(|a| a.key == key).map(|a| {
        if language == "en" {
            a.name.en.to_string()
        } else {
            a.name.de.to_string()
        }
    })
}

async fn get_register(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let context = measure_context(&auth, &headers).await;
    Ok(Json(build_register(&auth.db.pool, context).await?))
}

async fn activity_options(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let options: Vec<Value> = active_activities(&auth.db.pool)
        .await?
        .into_iter()
        .map(|a| {
            json!({
                "key": a.key,
                "name": a.name.json(),
                "health": a.health,
            })
        })
        .collect();
    Ok(Json(json!(options)))
}

async fn recipient_options(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    let register = build_register(&auth.db.pool, measure_context(&auth, &headers).await).await?;
    let mut options: Map<String, Value> = Map::new();
    if let Some(general) = register.get("general").and_then(Value::as_array) {
        for r in general {
            let id = r.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let name = r.get("name").and_then(Value::as_str).unwrap_or("");
            options.insert(
                id.clone(),
                json!({
                    "id": id,
                    "name": { "de": name, "en": name },
                    "source": "general",
                    "activities": [],
                }),
            );
        }
    }
    if let Some(activities) = register.get("activities").and_then(Value::as_array) {
        for activity in activities {
            let activity_name = activity.get("name").cloned().unwrap_or(json!({}));
            if let Some(recipients) = activity.get("recipients").and_then(Value::as_array) {
                for recipient in recipients {
                    if recipient.get("source").and_then(Value::as_str) == Some("processor") {
                        continue;
                    }
                    let id = recipient
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let entry = options.entry(id.clone()).or_insert_with(|| {
                        json!({
                            "id": id,
                            "name": recipient.get("name"),
                            "source": recipient.get("source"),
                            "activities": [],
                        })
                    });
                    if let Some(arr) = entry.get_mut("activities").and_then(Value::as_array_mut) {
                        arr.push(activity_name.clone());
                    }
                }
            }
        }
    }
    Ok(Json(json!(options.values().cloned().collect::<Vec<_>>())))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivityInput {
    legal_basis: Option<String>,
    recipients: Option<Vec<Value>>,
    third_country: Option<String>,
    remarks: Option<String>,
    version: Option<i32>,
}

async fn change_activity(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(key): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    if !is_active_key(&auth.db.pool, &key).await? {
        return Err(not_found("privacy.activityUnknown"));
    }
    let input: ActivityInput = parse_body(body)?;
    let legal_basis = text("legalBasis", &input.legal_basis.unwrap_or_default(), 2000)?;
    let third_country = text("thirdCountry", &input.third_country.unwrap_or_default(), 1000)?;
    let remarks = text("remarks", &input.remarks.unwrap_or_default(), 5000)?;
    let recipients_raw = input.recipients.unwrap_or_default();
    if recipients_raw.len() > 50 {
        return Err(invalid("recipients", "Too big: expected array to have <=50 items"));
    }
    let mut recipients = Vec::new();
    for (i, raw) in recipients_raw.iter().enumerate() {
        let Some(r) = normalize_recipient(raw) else {
            return Err(invalid(&format!("recipients.{i}"), "Invalid recipient"));
        };
        recipients.push(r);
    }
    let mut current = stored(&auth.db.pool).await?;
    let activities = current
        .get_mut("activities")
        .and_then(Value::as_object_mut)
        .expect("activities object");
    let existing = normalize_record(activities.get(&key));
    let current_version = existing.get("version").and_then(Value::as_i64).unwrap_or(1) as i32;
    assert_version(current_version, input.version)?;
    let unchanged = existing.get("legalBasis").and_then(Value::as_str) == Some(legal_basis.as_str())
        && existing.get("thirdCountry").and_then(Value::as_str) == Some(third_country.as_str())
        && existing.get("remarks").and_then(Value::as_str) == Some(remarks.as_str())
        && existing.get("recipients") == Some(&json!(recipients));
    if !unchanged {
        let new_version = current_version + 1;
        activities.insert(
            key.clone(),
            json!({
                "legalBasis": legal_basis,
                "recipients": recipients,
                "thirdCountry": third_country,
                "remarks": remarks,
                "version": new_version,
                "changedAt": iso(Utc::now()),
                "changedBy": user.display_name,
                "reviewedAt": null,
                "reviewedBy": null,
            }),
        );
        let mut tx = auth.db.pool.begin().await?;
        save_setting(&mut tx, &user, SECTION, current).await?;
        tx.commit().await?;
        audit(
            &auth.db.pool,
            Some(&user.id.to_string()),
            user.impersonator_id().as_deref(),
            "privacy.activity-changed",
            json!({ "activity": key, "version": new_version }),
        )
        .await?;
    }
    Ok(Json(build_register(&auth.db.pool, measure_context(&auth, &headers).await).await?))
}

#[derive(Deserialize)]
struct VersionBody {
    version: Option<i32>,
}

async fn review_activity(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(key): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    if !is_active_key(&auth.db.pool, &key).await? {
        return Err(not_found("privacy.activityUnknown"));
    }
    let input: VersionBody = parse_body(body).unwrap_or(VersionBody { version: None });
    let mut current = stored(&auth.db.pool).await?;
    let activities = current
        .get_mut("activities")
        .and_then(Value::as_object_mut)
        .expect("activities object");
    let mut existing = normalize_record(activities.get(&key));
    let current_version = existing.get("version").and_then(Value::as_i64).unwrap_or(1) as i32;
    assert_version(current_version, input.version)?;
    existing["reviewedAt"] = json!(iso(Utc::now()));
    existing["reviewedBy"] = json!(user.display_name);
    activities.insert(key.clone(), existing);
    let mut tx = auth.db.pool.begin().await?;
    save_setting(&mut tx, &user, SECTION, current).await?;
    tx.commit().await?;
    audit(
        &auth.db.pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.activity-reviewed",
        json!({ "activity": key, "version": current_version }),
    )
    .await?;
    Ok(Json(build_register(&auth.db.pool, measure_context(&auth, &headers).await).await?))
}

#[derive(Deserialize)]
struct GeneralBody {
    recipients: Option<Vec<Value>>,
}

async fn change_general(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    let input: GeneralBody = parse_body(body)?;
    let recipients_raw = input.recipients.unwrap_or_default();
    if recipients_raw.len() > 50 {
        return Err(invalid("recipients", "Too big: expected array to have <=50 items"));
    }
    let mut recipients = Vec::new();
    for (i, raw) in recipients_raw.iter().enumerate() {
        let Some(r) = normalize_recipient(raw) else {
            return Err(invalid(&format!("recipients.{i}"), "Invalid recipient"));
        };
        recipients.push(r);
    }
    let mut current = stored(&auth.db.pool).await?;
    current["general"] = json!(recipients);
    let mut tx = auth.db.pool.begin().await?;
    save_setting(&mut tx, &user, SECTION, current).await?;
    tx.commit().await?;
    let names: Vec<&str> = recipients
        .iter()
        .filter_map(|r| r.get("name").and_then(Value::as_str))
        .collect();
    audit(
        &auth.db.pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.recipients-changed",
        json!({ "recipients": names }),
    )
    .await?;
    Ok(Json(build_register(&auth.db.pool, measure_context(&auth, &headers).await).await?))
}

#[derive(Deserialize)]
struct ExportQuery {
    language: Option<String>,
    scope: Option<String>,
}

async fn export(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(format): Path<String>,
    Query(q): Query<ExportQuery>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    if format != "pdf" && format != "xlsx" {
        return Err(ForgaError::not_found());
    }
    let lang = if q.language.as_deref() == Some("en") {
        "en"
    } else {
        "de"
    };
    let dpia = q.scope.as_deref() == Some("dpia");
    let mut register = build_register(&auth.db.pool, measure_context(&auth, &headers).await).await?;
    if dpia {
        if let Some(activities) = register.get_mut("activities").and_then(Value::as_array_mut) {
            activities.retain(|a| a.get("health").and_then(Value::as_bool).unwrap_or(false));
        }
    }
    let today = berlin_today();
    let file = if format == "pdf" {
        crate::register_export::render_register_pdf(&register, lang, dpia, &today)
    } else {
        crate::register_export::render_register_xlsx(&register, lang, dpia, &today)?
    };
    let mut details = json!({ "format": format, "language": lang });
    if dpia {
        details["scope"] = json!("dpia");
    }
    audit(
        &auth.db.pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.register-exported",
        details,
    )
    .await?;
    let base = if dpia {
        if lang == "de" {
            "folgenabschaetzung-angaben"
        } else {
            "dpia-information"
        }
    } else if lang == "de" {
        "verarbeitungsverzeichnis"
    } else {
        "register-of-processing"
    };
    let filename = format!("{base}-{today}.{format}");
    let content_type = if format == "pdf" {
        documents::PDF_CONTENT_TYPE
    } else {
        documents::XLSX_CONTENT_TYPE
    };
    Ok(documents::file_response(file, content_type, &filename, false))
}
