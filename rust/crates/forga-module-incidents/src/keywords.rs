//! Alarm keyword writes (Nest `KeywordsController`): create, update and the Baden-Württemberg template.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor};
use forga_core::validate::{invalid, parse_body};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

const MANAGE: &str = "incidents.settings.manage";
const KEYWORD: &str = "incidents.alarm_keyword";

const MAIN_TYPES: &[&str] = &["fire", "technical-assistance", "false-alarm", "other"];
const TECHNICAL_CATEGORIES: &[&str] = &[
    "rescue-persons",
    "hazardous-materials",
    "oil-trace",
    "animal-rescue",
    "insects",
    "flood-weather",
    "storm",
    "other",
];
const FALSE_ALARM_TYPES: &[&str] = &["good-faith", "malicious", "fire-alarm-system"];
const COMPENSATION_KINDS: &[&str] = &["incident", "standby", "fire-watch"];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/incidents/keywords", post(create))
        .route("/api/incidents/keywords/{id}", put(update))
        .route("/api/incidents/keywords/templates/bw", post(apply_template))
        .with_state(auth)
}

fn yes() -> bool {
    true
}

fn kind_default() -> String {
    "incident".to_string()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeywordBody {
    key: String,
    name: Value,
    #[serde(default)]
    main_type: Option<String>,
    #[serde(default)]
    technical_category: Option<String>,
    #[serde(default)]
    false_alarm_type: Option<String>,
    #[serde(default = "yes")]
    requires_vehicle: bool,
    #[serde(default = "kind_default")]
    compensation_kind: String,
    #[serde(default = "yes")]
    active: bool,
}

struct KeywordFields {
    key: String,
    name: Value,
    main_type: Option<String>,
    technical_category: Option<String>,
    false_alarm_type: Option<String>,
    requires_vehicle: bool,
    compensation_kind: String,
    active: bool,
}

fn option_of(path: &str, value: &Option<String>, allowed: &[&str]) -> ApiResult<()> {
    match value {
        Some(v) if !allowed.contains(&v.as_str()) => Err(invalid(path, "Invalid option")),
        _ => Ok(()),
    }
}

/// `AlarmKeywordInput`.
fn keyword_fields(body: KeywordBody) -> ApiResult<KeywordFields> {
    let key = body.key.trim().to_string();
    if key.is_empty() {
        return Err(invalid("key", "Too small: expected string to have >=1 characters"));
    }
    if key.chars().count() > 40 {
        return Err(invalid("key", "Too big: expected string to have <=40 characters"));
    }
    let part = |lang: &str| -> ApiResult<String> {
        match body.name.get(lang).and_then(Value::as_str) {
            Some(v) if !v.is_empty() => Ok(v.to_string()),
            _ => Err(invalid(&format!("name.{lang}"), "Too small: expected string to have >=1 characters")),
        }
    };
    let name = json!({ "de": part("de")?, "en": part("en")? });
    option_of("mainType", &body.main_type, MAIN_TYPES)?;
    option_of("technicalCategory", &body.technical_category, TECHNICAL_CATEGORIES)?;
    option_of("falseAlarmType", &body.false_alarm_type, FALSE_ALARM_TYPES)?;
    option_of("compensationKind", &Some(body.compensation_kind.clone()), COMPENSATION_KINDS)?;
    Ok(KeywordFields {
        key,
        name,
        main_type: body.main_type,
        technical_category: body.technical_category,
        false_alarm_type: body.false_alarm_type,
        requires_vehicle: body.requires_vehicle,
        compensation_kind: body.compensation_kind,
        active: body.active,
    })
}

async fn authorize(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    require_permission(auth, &user, MANAGE).await?;
    Ok(user)
}

pub async fn keyword_dto(conn: &mut PgConnection, id: Uuid) -> ApiResult<Value> {
    let r = sqlx::query(
        r#"select id, key, name, main_type, technical_category, false_alarm_type, requires_vehicle,
                  compensation_kind, active, version
           from incidents.alarm_keyword where id = $1"#,
    )
    .bind(id)
    .fetch_optional(conn)
    .await?
    .ok_or_else(ForgaError::not_found)?;
    Ok(json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "key": r.get::<String, _>("key"),
        "name": r.get::<Value, _>("name"),
        "mainType": r.get::<Option<String>, _>("main_type"),
        "technicalCategory": r.get::<Option<String>, _>("technical_category"),
        "falseAlarmType": r.get::<Option<String>, _>("false_alarm_type"),
        "requiresVehicle": r.get::<bool, _>("requires_vehicle"),
        "compensationKind": r.get::<String, _>("compensation_kind"),
        "active": r.get::<bool, _>("active"),
        "version": r.get::<i32, _>("version"),
    }))
}

async fn insert_keyword(conn: &mut PgConnection, actor: &HistoryActor, f: &KeywordFields) -> ApiResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into incidents.alarm_keyword
           (id, key, name, main_type, technical_category, false_alarm_type, requires_vehicle, compensation_kind, active, version)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, 1)"#,
    )
    .bind(id)
    .bind(&f.key)
    .bind(&f.name)
    .bind(&f.main_type)
    .bind(&f.technical_category)
    .bind(&f.false_alarm_type)
    .bind(f.requires_vehicle)
    .bind(&f.compensation_kind)
    .bind(f.active)
    .execute(&mut *conn)
    .await?;
    history::record_created(conn, actor, KEYWORD, id, None, &[]).await?;
    Ok(id)
}

async fn create(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = authorize(&auth, &jar, &headers).await?;
    let fields = keyword_fields(parse_body(body)?)?;
    let actor = crate::access::actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let taken: bool = sqlx::query_scalar("select exists(select 1 from incidents.alarm_keyword where key = $1)")
        .bind(&fields.key)
        .fetch_one(&mut *tx)
        .await?;
    if taken {
        return Err(ForgaError::conflict("catalog.keyTaken").with_params(json!({ "key": fields.key })));
    }
    let id = insert_keyword(&mut tx, &actor, &fields).await?;
    let dto = keyword_dto(&mut tx, id).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(dto)))
}

/// The key stays fixed because incidents refer to it.
async fn update(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers).await?;
    let fields = keyword_fields(parse_body(body)?)?;
    let id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let actor = crate::access::actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let exists: Option<Uuid> = sqlx::query_scalar("select id from incidents.alarm_keyword where id = $1 for update")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    if exists.is_none() {
        return Err(ForgaError::not_found());
    }
    let before = history::load_fields(&mut tx, KEYWORD, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update incidents.alarm_keyword set name = $2, main_type = $3, technical_category = $4,
               false_alarm_type = $5, requires_vehicle = $6, compensation_kind = $7, active = $8
           where id = $1"#,
    )
    .bind(id)
    .bind(&fields.name)
    .bind(&fields.main_type)
    .bind(&fields.technical_category)
    .bind(&fields.false_alarm_type)
    .bind(fields.requires_vehicle)
    .bind(&fields.compensation_kind)
    .bind(fields.active)
    .execute(&mut *tx)
    .await?;
    if history::record_updated(&mut tx, &actor, KEYWORD, id, None, &before, &[]).await? {
        history::bump_version(&mut tx, KEYWORD, id).await?;
    }
    let dto = keyword_dto(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `(key, de, en, mainType, technicalCategory, falseAlarmType, requiresVehicle, compensationKind)`; the template of
/// Nest `BW_KEYWORD_TEMPLATE` (common keywords of dispatch centres in Baden-Württemberg).
type TemplateRow = (
    &'static str,
    &'static str,
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
    Option<&'static str>,
    bool,
    &'static str,
);

const TECH: Option<&str> = Some("technical-assistance");
const BW_KEYWORD_TEMPLATE: &[TemplateRow] = &[
    ("B1", "Brand klein", "Small fire", Some("fire"), None, None, true, "incident"),
    ("B2", "Brand mittel", "Medium fire", Some("fire"), None, None, true, "incident"),
    ("B3", "Brand groß", "Large fire", Some("fire"), None, None, true, "incident"),
    ("B-BMA", "Brandmeldeanlage", "Fire alarm system", Some("false-alarm"), None, Some("fire-alarm-system"), true, "incident"),
    ("B-PKW", "Fahrzeugbrand", "Vehicle fire", Some("fire"), None, None, true, "incident"),
    ("TH1", "Technische Hilfe klein", "Technical assistance small", TECH, Some("other"), None, true, "incident"),
    ("TH2", "Technische Hilfe mittel", "Technical assistance medium", TECH, Some("other"), None, true, "incident"),
    ("TH-Person", "Person in Not", "Person in distress", TECH, Some("rescue-persons"), None, true, "incident"),
    ("TH-VU", "Verkehrsunfall eingeklemmte Person", "Traffic accident, person trapped", TECH, Some("rescue-persons"), None, true, "incident"),
    ("TH-Öl", "Ölspur", "Oil trace", TECH, Some("oil-trace"), None, true, "incident"),
    ("TH-Tier", "Tierrettung", "Animal rescue", TECH, Some("animal-rescue"), None, true, "incident"),
    ("TH-Insekten", "Insekten", "Insects", TECH, Some("insects"), None, true, "incident"),
    ("TH-Wasser", "Wasser / Unwetter", "Flood / severe weather", TECH, Some("flood-weather"), None, true, "incident"),
    ("TH-Sturm", "Sturmschaden", "Storm damage", TECH, Some("storm"), None, true, "incident"),
    ("ABC", "Gefahrstoff", "Hazardous materials", TECH, Some("hazardous-materials"), None, true, "incident"),
    ("RD-Unterstützung", "Unterstützung Rettungsdienst", "Ambulance support", TECH, Some("other"), None, true, "incident"),
    ("BSW", "Brandsicherheitswache", "Fire watch", None, None, None, false, "fire-watch"),
    ("Sicherheitsdienst", "Sicherheitsdienst", "Security service", None, None, None, false, "incident"),
    ("Sonstiges", "Sonstiges", "Other", None, None, None, false, "incident"),
];

/// Adds the keywords of the template whose key is missing.
async fn apply_template(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = authorize(&auth, &jar, &headers).await?;
    let actor = crate::access::actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let existing: Vec<String> = sqlx::query_scalar("select key from incidents.alarm_keyword")
        .fetch_all(&mut *tx)
        .await?;
    let mut added = 0;
    for (key, de, en, main_type, category, false_alarm, requires_vehicle, kind) in BW_KEYWORD_TEMPLATE {
        if existing.iter().any(|k| k == key) {
            continue;
        }
        let fields = KeywordFields {
            key: (*key).to_string(),
            name: json!({ "de": de, "en": en }),
            main_type: main_type.map(str::to_string),
            technical_category: category.map(str::to_string),
            false_alarm_type: false_alarm.map(str::to_string),
            requires_vehicle: *requires_vehicle,
            compensation_kind: (*kind).to_string(),
            active: true,
        };
        insert_keyword(&mut tx, &actor, &fields).await?;
        added += 1;
    }
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!({ "added": added }))))
}
