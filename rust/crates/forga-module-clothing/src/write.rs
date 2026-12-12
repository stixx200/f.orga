//! Clothing write routes (Nest `ClothingController` / `ClothingService`): articles, pieces, issue and return,
//! washing, inspections, consumables and size profiles.
//!
//! Every change runs in one transaction and writes `core.history` entries for the historized entities (article, item,
//! care, inspection, size profile, consumable receipt) with `forga_core::history`. Issue records are not historized
//! (they are the person's own history).

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, Utc};
use forga_core::access::{assert_version, can_in, forbidden, grant, is_brigade, require_brigade, require_in};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor, HistoryParent};
use forga_core::validate::{berlin_today, check_date, invalid, parse_body, parse_uuid};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

const READ: &str = "clothing.read";
const ISSUE: &str = "clothing.issue";
const MANAGE: &str = "clothing.manage";
const SETTINGS: &str = "clothing.settings.manage";
const SELF: &str = "clothing.self";
/// `RESTRICTED_PERSONS_PERMISSION` of Nest.
const RESTRICTED_PERSONS: &str = "privacy.manage";

const ARTICLE: &str = "clothing.article";
const ITEM: &str = "clothing.item";
const CARE: &str = "clothing.care";
const INSPECTION: &str = "clothing.inspection";
const SIZE_PROFILE: &str = "clothing.size_profile";
const RECEIPT: &str = "clothing.consumable_receipt";

const ITEM_COLS: &str = "id, article_key, inventory_number, size, serial_number, barcode, rfid, manufacturer, \
    purchased_on, department_id, notes, status, holder_id, issued_on, swap_for_id, created_on, version";
const ISSUE_COLS: &str = "id, person_id, kind, article_key, item_id, inventory_number, size, quantity, date, notes, \
    retire, laundry, recorded_by, recorded_by_id, cancelled_at, cancelled_by, cancel_reason, recorded_at";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/clothing/articles", post(create_article))
        .route("/api/clothing/articles/template", post(apply_template))
        .route("/api/clothing/articles/{id}", put(update_article))
        .route("/api/clothing/items", post(create_item))
        .route("/api/clothing/items/{id}", get(item_detail).put(update_item))
        .route("/api/clothing/items/{id}/issue", post(issue_item))
        .route("/api/clothing/issue", post(issue_many))
        .route("/api/clothing/items/{id}/return", post(return_item))
        .route("/api/clothing/return", post(return_many))
        .route("/api/clothing/items/{id}/finish-laundry", post(finish_laundry))
        .route("/api/clothing/items/{id}/retire", post(retire_item))
        .route("/api/clothing/items/{id}/inspections", post(inspect))
        .route("/api/clothing/inspections", post(inspect_many))
        .route("/api/clothing/inspections/{id}/cancel", post(cancel_inspection))
        .route("/api/clothing/care", post(record_care))
        .route("/api/clothing/care/{id}/cancel", post(cancel_care))
        .route("/api/clothing/issues/{id}/cancel", post(cancel_issue))
        .route("/api/clothing/consumables", post(issue_consumable))
        .route("/api/clothing/consumables/receipts", post(receive_consumable))
        .route("/api/clothing/consumables/counts", post(count_consumable))
        .route("/api/clothing/persons/{person_id}", get(person_clothing_route))
        .route("/api/clothing/persons/{person_id}/sizes", put(set_sizes))
        .route("/api/clothing/me", get(me))
        .with_state(auth)
}

// ----- helpers -----

type Reply = ApiResult<(StatusCode, Json<Value>)>;

fn ok(value: Value) -> Reply {
    Ok((StatusCode::OK, Json(value)))
}

fn created(value: Value) -> Reply {
    Ok((StatusCode::CREATED, Json(value)))
}

fn bad(code: &str, params: Value) -> ForgaError {
    ForgaError::bad_request(code).with_params(params)
}

fn conflict(code: &str, params: Value) -> ForgaError {
    ForgaError::conflict(code).with_params(params)
}

/// CSRF, session and the permission held anywhere (Nest `@RequirePermissions`).
async fn authorize(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap, permission: &str) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    require_permission(auth, &user, permission).await?;
    Ok(user)
}

/// Session without a permission: the service checks (`@Get('persons/:id')` has no decorator in Nest).
async fn session(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    require_user(auth, jar, headers).await
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn not_found() -> ForgaError {
    ForgaError::not_found()
}

/// Issues, returns, washing and inspections are recorded when they happened, never in advance.
fn not_future(date: &str) -> ApiResult<()> {
    if date > berlin_today().as_str() {
        return Err(bad("clothing.dateInFuture", json!({ "date": date })));
    }
    Ok(())
}

/// `z.string().trim().max(max)` with default `''`.
fn text(path: &str, value: &str, max: usize) -> ApiResult<String> {
    forga_core::validate::text(path, value, max)
}

fn nonempty(path: &str, value: &str, max: usize) -> ApiResult<String> {
    let value = text(path, value, max)?;
    if value.is_empty() {
        return Err(invalid(path, "Too small: expected string to have >=1 characters"));
    }
    Ok(value)
}

fn code(path: &str, value: &Option<String>, rfid: bool) -> ApiResult<Option<String>> {
    forga_core::validate::item_code(path, value, rfid)
}

fn reason(value: Value) -> ApiResult<String> {
    #[derive(Deserialize)]
    struct Body {
        reason: String,
    }
    let body: Body = parse_body(value)?;
    let reason = text("reason", &body.reason, 500)?;
    if reason.chars().count() < 3 {
        return Err(invalid("reason", "Too small: expected string to have >=3 characters"));
    }
    Ok(reason)
}

// ----- persons (masterdata / privacy, read directly) -----

struct Person {
    id: String,
    status: String,
    department_ids: Vec<String>,
}

/// Person snapshot of masterdata: status and the departments of the active memberships (primary first).
async fn load_person(conn: &mut PgConnection, id: &str) -> ApiResult<Person> {
    let unknown = || bad("clothing.unknownPerson", json!({}));
    let uuid = Uuid::parse_str(id).map_err(|_| unknown())?;
    let status: Option<String> = sqlx::query_scalar("select status from masterdata.person where id = $1")
        .bind(uuid)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(status) = status else { return Err(unknown()) };
    let today = berlin_today();
    let departments: Vec<String> = sqlx::query_scalar(
        r#"select department_id::text from masterdata.membership
           where person_id = $1 and "from" <= $2::date and ("to" is null or "to" >= $2::date)
           order by "primary" desc, "from" asc"#,
    )
    .bind(uuid)
    .bind(&today)
    .fetch_all(&mut *conn)
    .await?;
    Ok(Person {
        id: uuid.to_string(),
        status,
        department_ids: departments,
    })
}

fn restricted_error() -> ForgaError {
    ForgaError::new(StatusCode::FORBIDDEN, "privacy.processingRestricted")
}

/// Nest `assertNotRestricted`: restricted persons open only with `privacy.manage` (or its step-up).
async fn assert_not_restricted(auth: &AuthState, user: &AuthedUser, person_id: &str) -> ApiResult<()> {
    if !forga_core::privacy::is_restricted(&auth.db.pool, person_id).await? || AuthState::can(user, RESTRICTED_PERSONS)
    {
        return Ok(());
    }
    if auth.step_up_blocks(user, RESTRICTED_PERSONS).await? {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled));
    }
    Err(restricted_error())
}

/// The permission in one of the person's departments.
fn can_for_person(user: &AuthedUser, permission: &str, person: &Person) -> bool {
    is_brigade(user, permission) || person.department_ids.iter().any(|d| can_in(user, permission, d))
}

/// Pieces go to active members only: not to persons who left, and not to the veterans.
async fn recipient(pool: &sqlx::PgPool, conn: &mut PgConnection, user: &AuthedUser, person_id: &str) -> ApiResult<Person> {
    let person = load_person(conn, person_id).await?;
    if forga_core::privacy::is_restricted(pool, person_id).await? {
        return Err(restricted_error());
    }
    if person.status == "left" {
        return Err(bad("clothing.personLeft", json!({})));
    }
    if person.status == "veterans" {
        return Err(bad("clothing.personVeteran", json!({})));
    }
    if !can_for_person(user, ISSUE, &person) {
        return Err(forbidden(ISSUE));
    }
    Ok(person)
}

// ----- articles -----

struct ArticleRec {
    key: String,
    kind: String,
    active: bool,
    sizes: Vec<String>,
}

fn string_list(value: Value) -> Vec<String> {
    value
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

async fn article_by_key(conn: &mut PgConnection, key: &str) -> ApiResult<ArticleRec> {
    let row = sqlx::query("select key, kind, active, sizes from clothing.article where key = $1")
        .bind(key)
        .fetch_optional(conn)
        .await?;
    let Some(r) = row else {
        return Err(bad("clothing.unknownArticle", json!({ "key": key })));
    };
    Ok(ArticleRec {
        key: r.get("key"),
        kind: r.get("kind"),
        active: r.get("active"),
        sizes: string_list(r.get("sizes")),
    })
}

/// The size must be one of the article's sizes (when it has any).
fn assert_size(article: &ArticleRec, size: &str) -> ApiResult<()> {
    if !size.is_empty() && !article.sizes.is_empty() && !article.sizes.iter().any(|s| s == size) {
        return Err(bad("clothing.unknownSize", json!({ "size": size })));
    }
    Ok(())
}

/// Consumables of an article with sizes are counted per size: handing out, receiving and counting need one.
fn assert_consumable_size(article: &ArticleRec, size: &str) -> ApiResult<()> {
    if !article.sizes.is_empty() && size.is_empty() {
        return Err(bad("clothing.sizeRequired", json!({ "articleKey": article.key })));
    }
    assert_size(article, size)
}

fn article_dto(r: &PgRow) -> Value {
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "key": r.get::<String, _>("key"),
        "name": r.get::<Value, _>("name"),
        "kind": r.get::<String, _>("kind"),
        "sizes": r.get::<Value, _>("sizes"),
        "textile": r.get::<bool, _>("textile"),
        "impregnationMonths": r.get::<Option<i32>, _>("impregnation_months"),
        "inspectionMonths": r.get::<Option<i32>, _>("inspection_months"),
        "active": r.get::<bool, _>("active"),
        "sortOrder": r.get::<i32, _>("sort_order"),
        "minimumStock": r.get::<Value, _>("minimum_stock"),
        "version": r.get::<i32, _>("version"),
    })
}

async fn article_by_id(conn: &mut PgConnection, id: Uuid) -> ApiResult<Option<Value>> {
    let row = sqlx::query(
        r#"select id, key, name, kind, sizes, textile, impregnation_months, inspection_months,
                  active, sort_order, minimum_stock, version
           from clothing.article where id = $1"#,
    )
    .bind(id)
    .fetch_optional(conn)
    .await?;
    Ok(row.as_ref().map(article_dto))
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArticleBody {
    key: String,
    name: Value,
    kind: String,
    #[serde(default)]
    sizes: Vec<String>,
    #[serde(default)]
    textile: bool,
    #[serde(default)]
    impregnation_months: Option<i64>,
    #[serde(default)]
    inspection_months: Option<i64>,
    #[serde(default = "default_true")]
    active: bool,
    #[serde(default)]
    sort_order: i64,
    #[serde(default)]
    minimum_stock: BTreeMap<String, i64>,
}

/// Article fields as stored (Nest `articleFields` after `ArticleInput`).
struct ArticleFields {
    key: String,
    name: Value,
    kind: String,
    sizes: Vec<String>,
    textile: bool,
    impregnation_months: Option<i32>,
    inspection_months: Option<i32>,
    active: bool,
    sort_order: i32,
    minimum_stock: Value,
}

fn months(path: &str, value: Option<i64>) -> ApiResult<Option<i32>> {
    match value {
        None => Ok(None),
        Some(m) if (1..=120).contains(&m) => Ok(Some(m as i32)),
        Some(_) => Err(invalid(path, "Expected a whole number between 1 and 120")),
    }
}

fn article_fields(body: ArticleBody) -> ApiResult<ArticleFields> {
    forga_core::validate::check_key("key", &body.key)?;
    let name = body.name.as_object();
    let part = |lang: &str| -> ApiResult<String> {
        match name.and_then(|n| n.get(lang)).and_then(Value::as_str) {
            Some(v) if !v.is_empty() => Ok(v.to_string()),
            _ => Err(invalid(&format!("name.{lang}"), "Too small: expected string to have >=1 characters")),
        }
    };
    let name = json!({ "de": part("de")?, "en": part("en")? });
    if body.kind != "consumable" && body.kind != "inventory" {
        return Err(invalid("kind", "Invalid option: expected one of \"consumable\"|\"inventory\""));
    }
    let mut sizes = Vec::new();
    for (i, size) in body.sizes.iter().enumerate() {
        let size = size.trim();
        if size.is_empty() {
            return Err(invalid(&format!("sizes.{i}"), "Too small: expected string to have >=1 characters"));
        }
        sizes.push(size.to_string());
    }
    let impregnation = months("impregnationMonths", body.impregnation_months)?;
    let inspection = months("inspectionMonths", body.inspection_months)?;
    let sort_order = i32::try_from(body.sort_order).map_err(|_| invalid("sortOrder", "Invalid integer"))?;
    let mut minimum = Map::new();
    for (size, count) in &body.minimum_stock {
        if !(0..=10_000).contains(count) {
            return Err(invalid(&format!("minimumStock.{size}"), "Expected a whole number between 0 and 10000"));
        }
        // Minimum stock only for the article's sizes (or `''` without sizes); 0 means none.
        let allowed = if sizes.is_empty() { size.is_empty() } else { sizes.contains(size) };
        if *count > 0 && allowed {
            minimum.insert(size.clone(), json!(count));
        }
    }
    let inventory = body.kind == "inventory";
    Ok(ArticleFields {
        key: body.key,
        name,
        kind: body.kind,
        sizes,
        // Washing and inspections are recorded for pieces only.
        textile: inventory && body.textile,
        impregnation_months: if inventory && body.textile { impregnation } else { None },
        inspection_months: if inventory { inspection } else { None },
        active: body.active,
        sort_order,
        minimum_stock: Value::Object(minimum),
    })
}

async fn insert_article(conn: &mut PgConnection, actor: &HistoryActor, f: &ArticleFields) -> ApiResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into clothing.article
           (id, key, name, kind, sizes, textile, impregnation_months, inspection_months, active, sort_order,
            minimum_stock, version)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 1)"#,
    )
    .bind(id)
    .bind(&f.key)
    .bind(&f.name)
    .bind(&f.kind)
    .bind(json!(f.sizes))
    .bind(f.textile)
    .bind(f.impregnation_months)
    .bind(f.inspection_months)
    .bind(f.active)
    .bind(f.sort_order)
    .bind(&f.minimum_stock)
    .execute(&mut *conn)
    .await?;
    history::record_created_skipping(conn, actor, ARTICLE, id, None, &[], &[]).await?;
    Ok(id)
}

async fn create_article(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, SETTINGS).await?;
    let fields = article_fields(parse_body(body)?)?;
    require_brigade(&user, SETTINGS)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let taken: bool = sqlx::query_scalar("select exists(select 1 from clothing.article where key = $1)")
        .bind(&fields.key)
        .fetch_one(&mut *tx)
        .await?;
    if taken {
        return Err(conflict("clothing.articleKeyTaken", json!({ "key": fields.key })));
    }
    let id = insert_article(&mut tx, &actor, &fields).await?;
    let dto = article_by_id(&mut tx, id).await?.ok_or_else(not_found)?;
    tx.commit().await?;
    created(dto)
}

async fn update_article(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, SETTINGS).await?;
    let fields = article_fields(parse_body(body)?)?;
    require_brigade(&user, SETTINGS)?;
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let row = sqlx::query("select key, kind from clothing.article where id = $1 for update")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    let (key, kind): (String, String) = (row.get("key"), row.get("kind"));
    if key != fields.key {
        return Err(bad("clothing.articleKeyFixed", json!({})));
    }
    // Pieces exist only for inventory articles; the kind of an article with pieces stays.
    if kind != fields.kind {
        let has_items: bool = sqlx::query_scalar("select exists(select 1 from clothing.item where article_key = $1)")
            .bind(&key)
            .fetch_one(&mut *tx)
            .await?;
        if has_items {
            return Err(bad("clothing.articleKindFixed", json!({})));
        }
    }
    let before = history::load_fields(&mut tx, ARTICLE, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update clothing.article set name = $2, kind = $3, sizes = $4, textile = $5, impregnation_months = $6,
               inspection_months = $7, active = $8, sort_order = $9, minimum_stock = $10
           where id = $1"#,
    )
    .bind(id)
    .bind(&fields.name)
    .bind(&fields.kind)
    .bind(json!(fields.sizes))
    .bind(fields.textile)
    .bind(fields.impregnation_months)
    .bind(fields.inspection_months)
    .bind(fields.active)
    .bind(fields.sort_order)
    .bind(&fields.minimum_stock)
    .execute(&mut *tx)
    .await?;
    if history::record_updated(&mut tx, &actor, ARTICLE, id, None, &before, &[]).await? {
        history::bump_version(&mut tx, ARTICLE, id).await?;
    }
    let dto = article_by_id(&mut tx, id).await?.ok_or_else(not_found)?;
    tx.commit().await?;
    ok(dto)
}

/// Common articles of a fire brigade's clothing store (Nest `ARTICLE_TEMPLATE`): key, de, en, kind, textile,
/// impregnation months, inspection months, sort order.
type TemplateRow = (&'static str, &'static str, &'static str, &'static str, bool, Option<i64>, Option<i64>, i64);
const ARTICLE_TEMPLATE: &[TemplateRow] = &[
    ("jacket", "Einsatzjacke", "Turnout jacket", "inventory", true, Some(12), Some(12), 10),
    ("trousers", "Einsatzhose", "Turnout trousers", "inventory", true, Some(12), Some(12), 20),
    ("breathing-apparatus-trousers", "Atemschutz-Überhose", "Breathing apparatus overtrousers", "inventory", true, Some(12), Some(12), 30),
    ("boots", "Feuerwehrstiefel", "Fire boots", "inventory", false, None, Some(12), 40),
    ("helmet", "Feuerwehrhelm", "Fire helmet", "inventory", false, None, Some(12), 50),
    ("hood", "Feuerschutzhaube", "Flash hood", "consumable", false, None, None, 60),
    ("gloves", "Feuerwehrschutzhandschuhe", "Firefighting gloves", "consumable", false, None, None, 70),
    ("cap", "Mütze", "Cap", "consumable", false, None, None, 80),
    ("t-shirt", "T-Shirt", "T-shirt", "consumable", false, None, None, 90),
];

/// Adds the articles of the template whose key is missing.
async fn apply_template(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> Reply {
    let user = authorize(&auth, &jar, &headers, SETTINGS).await?;
    require_brigade(&user, SETTINGS)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let existing: HashSet<String> = sqlx::query_scalar("select key from clothing.article")
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
    let mut added = 0;
    for (key, de, en, kind, textile, impregnation, inspection, sort_order) in ARTICLE_TEMPLATE {
        if existing.contains(*key) {
            continue;
        }
        let fields = article_fields(ArticleBody {
            key: (*key).to_string(),
            name: json!({ "de": de, "en": en }),
            kind: (*kind).to_string(),
            sizes: vec![],
            textile: *textile,
            impregnation_months: *impregnation,
            inspection_months: *inspection,
            active: true,
            sort_order: *sort_order,
            minimum_stock: BTreeMap::new(),
        })?;
        insert_article(&mut tx, &actor, &fields).await?;
        added += 1;
    }
    tx.commit().await?;
    created(json!({ "added": added }))
}

// ----- pieces -----

#[derive(Debug, Clone)]
struct ItemRec {
    id: Uuid,
    article_key: String,
    inventory_number: String,
    size: String,
    purchased_on: Option<String>,
    department_id: String,
    status: String,
    holder_id: Option<String>,
    issued_on: Option<String>,
    version: i32,
}

impl ItemRec {
    fn from_row(r: &PgRow) -> Self {
        Self {
            id: r.get("id"),
            article_key: r.get("article_key"),
            inventory_number: r.get("inventory_number"),
            size: r.get("size"),
            purchased_on: r.get("purchased_on"),
            department_id: r.get("department_id"),
            status: r.get("status"),
            holder_id: r.get("holder_id"),
            issued_on: r.get("issued_on"),
            version: r.get("version"),
        }
    }
}

/// Item with the permission in its department: unknown or not readable → 404, else the permission or 403.
async fn load_item(conn: &mut PgConnection, user: &AuthedUser, id: &str, permission: &str) -> ApiResult<ItemRec> {
    let id = Uuid::parse_str(id).map_err(|_| not_found())?;
    let sql = format!("select {ITEM_COLS} from clothing.item where id = $1 for update");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id).fetch_optional(conn).await?;
    let Some(row) = row else { return Err(not_found()) };
    let item = ItemRec::from_row(&row);
    if !can_in(user, READ, &item.department_id) {
        return Err(not_found());
    }
    require_in(user, permission, &item.department_id)?;
    Ok(item)
}

/// Item DTOs in the order of `ids` (due dates, blocks: the read model of `GET /items`).
async fn item_dtos(auth: &AuthState, ids: &[Uuid]) -> ApiResult<Vec<Value>> {
    let sql = format!(
        "select {ITEM_COLS} from clothing.item where id = any($1) order by array_position($1, id)"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(ids).fetch_all(&auth.db.pool).await?;
    super::to_item_dtos(auth, rows).await
}

async fn one_item_dto(auth: &AuthState, id: Uuid) -> ApiResult<Value> {
    item_dtos(auth, &[id]).await?.into_iter().next().ok_or_else(not_found)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemBody {
    article_key: String,
    inventory_number: String,
    #[serde(default)]
    size: String,
    #[serde(default)]
    serial_number: String,
    #[serde(default)]
    barcode: Option<String>,
    #[serde(default)]
    rfid: Option<String>,
    #[serde(default)]
    manufacturer: String,
    #[serde(default)]
    purchased_on: Option<String>,
    department_id: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    version: Option<i32>,
}

struct ItemFields {
    article_key: String,
    inventory_number: String,
    size: String,
    serial_number: String,
    barcode: Option<String>,
    rfid: Option<String>,
    manufacturer: String,
    purchased_on: Option<String>,
    department_id: String,
    notes: String,
    version: Option<i32>,
}

fn item_fields(body: ItemBody) -> ApiResult<ItemFields> {
    if body.article_key.is_empty() {
        return Err(invalid("articleKey", "Too small: expected string to have >=1 characters"));
    }
    if let Some(date) = &body.purchased_on {
        check_date("purchasedOn", date)?;
    }
    let department_id = parse_uuid("departmentId", &body.department_id)?.to_string();
    Ok(ItemFields {
        inventory_number: nonempty("inventoryNumber", &body.inventory_number, 50)?,
        size: text("size", &body.size, 500)?,
        serial_number: text("serialNumber", &body.serial_number, 500)?,
        barcode: code("barcode", &body.barcode, false)?,
        rfid: code("rfid", &body.rfid, true)?,
        manufacturer: text("manufacturer", &body.manufacturer, 500)?,
        purchased_on: body.purchased_on,
        notes: text("notes", &body.notes, 500)?,
        article_key: body.article_key,
        department_id,
        version: body.version,
    })
}

/// Barcode and RFID chip belong to one piece only.
async fn assert_codes_free(conn: &mut PgConnection, f: &ItemFields, except: Option<Uuid>) -> ApiResult<()> {
    for (field, value) in [("barcode", &f.barcode), ("rfid", &f.rfid)] {
        let Some(value) = value else { continue };
        let sql = format!(
            "select exists(select 1 from clothing.item where {field} = $1 and ($2::uuid is null or id <> $2))"
        );
        let taken: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str())).bind(value).bind(except).fetch_one(&mut *conn).await?;
        if taken {
            return Err(conflict("codes.taken", json!({ "field": field, "value": value })));
        }
    }
    Ok(())
}

async fn inventory_number_taken(conn: &mut PgConnection, number: &str) -> ApiResult<bool> {
    Ok(sqlx::query_scalar("select exists(select 1 from clothing.item where inventory_number = $1)")
        .bind(number)
        .fetch_one(conn)
        .await?)
}

async fn create_item(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, MANAGE).await?;
    let f = item_fields(parse_body(body)?)?;
    require_in(&user, MANAGE, &f.department_id)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let article = article_by_key(&mut tx, &f.article_key).await?;
    if article.kind != "inventory" {
        return Err(bad("clothing.notInventoried", json!({})));
    }
    if !article.active {
        return Err(bad("clothing.articleInactive", json!({})));
    }
    assert_size(&article, &f.size)?;
    if let Some(date) = &f.purchased_on {
        not_future(date)?;
    }
    if inventory_number_taken(&mut tx, &f.inventory_number).await? {
        return Err(conflict("clothing.inventoryNumberTaken", json!({ "number": f.inventory_number })));
    }
    assert_codes_free(&mut tx, &f, None).await?;
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into clothing.item
           (id, article_key, inventory_number, size, serial_number, barcode, rfid, manufacturer, purchased_on,
            department_id, notes, status, holder_id, issued_on, created_on, version)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'stock', null, null, $12, 1)"#,
    )
    .bind(id)
    .bind(&f.article_key)
    .bind(&f.inventory_number)
    .bind(&f.size)
    .bind(&f.serial_number)
    .bind(&f.barcode)
    .bind(&f.rfid)
    .bind(&f.manufacturer)
    .bind(&f.purchased_on)
    .bind(&f.department_id)
    .bind(&f.notes)
    .bind(berlin_today())
    .execute(&mut *tx)
    .await?;
    history::record_created_skipping(&mut tx, &actor, ITEM, id, None, &[], &[]).await?;
    tx.commit().await?;
    created(one_item_dto(&auth, id).await?)
}

async fn update_item(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, MANAGE).await?;
    let f = item_fields(parse_body(body)?)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let item = load_item(&mut tx, &user, &id, MANAGE).await?;
    assert_version(item.version, f.version)?;
    require_in(&user, MANAGE, &f.department_id)?;
    if f.article_key != item.article_key {
        return Err(bad("clothing.articleFixed", json!({})));
    }
    // Pieces recorded before the article's sizes were set keep their size.
    if f.size != item.size {
        let article = article_by_key(&mut tx, &item.article_key).await?;
        assert_size(&article, &f.size)?;
    }
    if let Some(date) = &f.purchased_on {
        if Some(date) != item.purchased_on.as_ref() {
            not_future(date)?;
        }
    }
    if f.inventory_number != item.inventory_number && inventory_number_taken(&mut tx, &f.inventory_number).await? {
        return Err(conflict("clothing.inventoryNumberTaken", json!({ "number": f.inventory_number })));
    }
    assert_codes_free(&mut tx, &f, Some(item.id)).await?;
    let before = history::load_fields(&mut tx, ITEM, item.id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update clothing.item set inventory_number = $2, size = $3, serial_number = $4, barcode = $5, rfid = $6,
               manufacturer = $7, purchased_on = $8, department_id = $9, notes = $10
           where id = $1"#,
    )
    .bind(item.id)
    .bind(&f.inventory_number)
    .bind(&f.size)
    .bind(&f.serial_number)
    .bind(&f.barcode)
    .bind(&f.rfid)
    .bind(&f.manufacturer)
    .bind(&f.purchased_on)
    .bind(&f.department_id)
    .bind(&f.notes)
    .execute(&mut *tx)
    .await?;
    if history::record_updated(&mut tx, &actor, ITEM, item.id, None, &before, &[]).await? {
        history::bump_version(&mut tx, ITEM, item.id).await?;
    }
    tx.commit().await?;
    ok(one_item_dto(&auth, item.id).await?)
}

/// New state of a piece (status, holder, issue date); always a change, so the version is bumped.
async fn set_item_state(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    id: Uuid,
    status: &str,
    holder_id: Option<&str>,
    issued_on: Option<&str>,
) -> ApiResult<()> {
    set_item_state_swap(conn, actor, id, status, holder_id, issued_on, None).await
}

/// Like [`set_item_state`]; `swap_for` `Some(value)` also sets the swap garment link (`Some(None)` clears it), `None`
/// leaves it as it is (Nest `Object.assign(item, { swapForId })`).
async fn set_item_state_swap(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    id: Uuid,
    status: &str,
    holder_id: Option<&str>,
    issued_on: Option<&str>,
    swap_for: Option<Option<&str>>,
) -> ApiResult<()> {
    let before = history::load_fields(conn, ITEM, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        "update clothing.item set status = $2, holder_id = $3, issued_on = $4,
                swap_for_id = case when $5 then $6 else swap_for_id end where id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(holder_id)
    .bind(issued_on)
    .bind(swap_for.is_some())
    .bind(swap_for.flatten())
    .execute(&mut *conn)
    .await?;
    if history::record_updated(conn, actor, ITEM, id, None, &before, &[]).await? {
        history::bump_version(conn, ITEM, id).await?;
    }
    Ok(())
}

struct NewIssue<'a> {
    person_id: &'a str,
    kind: &'a str,
    article_key: &'a str,
    item_id: Option<Uuid>,
    inventory_number: Option<&'a str>,
    size: &'a str,
    quantity: i32,
    date: &'a str,
    notes: &'a str,
    retire: bool,
    laundry: bool,
}

async fn insert_issue(conn: &mut PgConnection, user: &AuthedUser, n: NewIssue<'_>, recorded_at: DateTime<Utc>) -> ApiResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into clothing.issue
           (id, person_id, kind, article_key, item_id, inventory_number, size, quantity, date, notes, retire,
            laundry, recorded_by, recorded_by_id, cancelled_at, cancelled_by, cancel_reason, recorded_at)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, null, null, '', $15)"#,
    )
    .bind(id)
    .bind(n.person_id)
    .bind(n.kind)
    .bind(n.article_key)
    .bind(n.item_id.map(|i| i.to_string()))
    .bind(n.inventory_number)
    .bind(n.size)
    .bind(n.quantity)
    .bind(n.date)
    .bind(n.notes)
    .bind(n.retire)
    .bind(n.laundry)
    .bind(&user.display_name)
    .bind(user.id.to_string())
    .bind(recorded_at)
    .execute(conn)
    .await?;
    Ok(id)
}

fn issue_dto(r: &PgRow) -> Value {
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "personId": r.get::<String, _>("person_id"),
        "kind": r.get::<String, _>("kind"),
        "articleKey": r.get::<String, _>("article_key"),
        "itemId": r.get::<Option<String>, _>("item_id"),
        "inventoryNumber": r.get::<Option<String>, _>("inventory_number"),
        "size": r.get::<String, _>("size"),
        "quantity": r.get::<i32, _>("quantity"),
        "date": r.get::<String, _>("date"),
        "notes": r.get::<String, _>("notes"),
        "retire": r.get::<bool, _>("retire"),
        "laundry": r.get::<bool, _>("laundry"),
        "recordedBy": r.get::<String, _>("recorded_by"),
        "recordedById": r.get::<Option<String>, _>("recorded_by_id"),
        "cancelledAt": r.get::<Option<DateTime<Utc>>, _>("cancelled_at").map(iso),
        "cancelledBy": r.get::<Option<String>, _>("cancelled_by"),
        "cancelReason": r.get::<String, _>("cancel_reason"),
    })
}

async fn issue_by_id(conn: &mut PgConnection, id: Uuid) -> ApiResult<Value> {
    let sql = format!("select {ISSUE_COLS} from clothing.issue where id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id).fetch_one(conn).await?;
    Ok(issue_dto(&row))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueBody {
    person_id: String,
    date: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    accept_overdue_inspection: bool,
    #[serde(default)]
    item_ids: Vec<String>,
}

struct IssueInput {
    person_id: String,
    date: String,
    notes: String,
    accept_overdue_inspection: bool,
    item_ids: Vec<String>,
}

fn issue_input(body: IssueBody, many: bool) -> ApiResult<IssueInput> {
    let person_id = parse_uuid("personId", &body.person_id)?.to_string();
    check_date("date", &body.date)?;
    if many {
        if body.item_ids.is_empty() || body.item_ids.len() > 100 {
            return Err(invalid("itemIds", "Expected between 1 and 100 items"));
        }
        for (i, id) in body.item_ids.iter().enumerate() {
            parse_uuid(&format!("itemIds.{i}"), id)?;
        }
    }
    Ok(IssueInput {
        person_id,
        date: body.date,
        notes: text("notes", &body.notes, 500)?,
        accept_overdue_inspection: body.accept_overdue_inspection,
        item_ids: body.item_ids,
    })
}

fn dedupe(ids: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    ids.iter().filter(|id| seen.insert((*id).clone())).cloned().collect()
}

fn latest(dates: impl Iterator<Item = String>) -> Option<String> {
    dates.max()
}

/// Several pieces in stock to one person in one step (all or none).
async fn issue_pieces(auth: &AuthState, user: &AuthedUser, input: IssueInput) -> ApiResult<Vec<Value>> {
    let actor = HistoryActor::from(user);
    let mut tx = auth.db.pool.begin().await?;
    let ids = dedupe(&input.item_ids);
    let mut items = Vec::new();
    for id in &ids {
        items.push(load_item(&mut tx, user, id, ISSUE).await?);
    }
    not_future(&input.date)?;
    let uuids: Vec<Uuid> = items.iter().map(|i| i.id).collect();
    let keys: Vec<String> = items.iter().map(|i| i.article_key.clone()).collect();
    let active: HashSet<String> = sqlx::query_scalar("select key from clothing.article where key = any($1) and active")
        .bind(&keys)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
    let dtos = item_dtos(auth, &uuids).await?;
    let uuid_strings: Vec<String> = uuids.iter().map(ToString::to_string).collect();
    let return_rows = sqlx::query(
        "select item_id, date from clothing.issue where item_id = any($1) and kind = 'return' and cancelled_at is null",
    )
    .bind(&uuid_strings)
    .fetch_all(&mut *tx)
    .await?;
    let returns: Vec<(String, String)> = return_rows.iter().map(|r| (r.get("item_id"), r.get("date"))).collect();
    let today = berlin_today();
    for (item, dto) in items.iter().zip(&dtos) {
        let number = item.inventory_number.clone();
        if item.status != "stock" {
            return Err(bad("clothing.notInStock", json!({ "status": item.status, "number": number })));
        }
        if !active.contains(&item.article_key) {
            return Err(bad("clothing.articleInactive", json!({ "number": number })));
        }
        let blocked = dto.get("blockedBy").and_then(Value::as_array).cloned().unwrap_or_default();
        if let Some(first) = blocked.first() {
            let code = if first == "inspection" { "clothing.failedInspection" } else { "clothing.awaitingLaundry" };
            return Err(bad(code, json!({ "number": number })));
        }
        if let Some(due) = dto.get("inspectionDueOn").and_then(Value::as_str) {
            if due < today.as_str() && !input.accept_overdue_inspection {
                return Err(conflict("clothing.inspectionOverdue", json!({ "number": number, "dueOn": due })));
            }
        }
        if let Some(purchased) = &item.purchased_on {
            if input.date.as_str() < purchased.as_str() {
                return Err(bad("clothing.issueBeforePurchase", json!({ "number": number })));
            }
        }
        let id = item.id.to_string();
        let last_return = latest(returns.iter().filter(|(i, _)| *i == id).map(|(_, d)| d.clone()));
        if let Some(date) = last_return {
            if input.date < date {
                return Err(bad("clothing.issueBeforeReturn", json!({ "number": number, "date": date })));
            }
        }
    }
    // The pieces first: a piece not in stock is the more useful answer than the person.
    let person = recipient(&auth.db.pool, &mut tx, user, &input.person_id).await?;
    let recorded_at = Utc::now();
    for item in &items {
        set_item_state(&mut tx, &actor, item.id, "issued", Some(&person.id), Some(&input.date)).await?;
        insert_issue(
            &mut tx,
            user,
            NewIssue {
                person_id: &person.id,
                kind: "issue",
                article_key: &item.article_key,
                item_id: Some(item.id),
                inventory_number: Some(&item.inventory_number),
                size: &item.size,
                quantity: 1,
                date: &input.date,
                notes: &input.notes,
                retire: false,
                laundry: false,
            },
            recorded_at,
        )
        .await?;
    }
    tx.commit().await?;
    item_dtos(auth, &uuids).await
}

async fn issue_item(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let mut input = issue_input(parse_body(body)?, false)?;
    input.item_ids = vec![id];
    let items = issue_pieces(&auth, &user, input).await?;
    ok(items.into_iter().next().unwrap_or(Value::Null))
}

async fn issue_many(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let input = issue_input(parse_body(body)?, true)?;
    ok(json!(issue_pieces(&auth, &user, input).await?))
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ReturnEntry {
    #[serde(default)]
    item_id: String,
    #[serde(default)]
    retire: bool,
    #[serde(default)]
    laundry: bool,
    /// With `laundry`: a piece of the same article from stock that the person receives meanwhile (swap garment).
    #[serde(default)]
    swap_item_id: Option<String>,
}

#[derive(Deserialize)]
struct ReturnBody {
    date: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    items: Vec<ReturnEntry>,
    #[serde(default)]
    retire: bool,
    #[serde(default)]
    laundry: bool,
}

/// Takes several pieces back in one step (all or none); retiring needs `clothing.manage` for the piece's department.
async fn return_pieces(auth: &AuthState, user: &AuthedUser, date: &str, notes: &str, entries: Vec<ReturnEntry>) -> ApiResult<Vec<Value>> {
    let actor = HistoryActor::from(user);
    let mut tx = auth.db.pool.begin().await?;
    not_future(date)?;
    // The same piece twice: the last entry counts, at the position of the first.
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, ReturnEntry> = HashMap::new();
    for entry in entries {
        if !by_id.contains_key(&entry.item_id) {
            order.push(entry.item_id.clone());
        }
        by_id.insert(entry.item_id.clone(), entry);
    }
    let mut items = Vec::new();
    for id in &order {
        items.push(load_item(&mut tx, user, id, ISSUE).await?);
    }
    let textile: HashSet<String> = sqlx::query_scalar("select key from clothing.article where textile")
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
    // Swap garments for pieces that go to the laundry: from stock, of the same article, not blocked, each used once.
    let swap_ids: Vec<String> = order.iter().filter_map(|id| by_id[id].swap_item_id.clone()).collect();
    let distinct: HashSet<&String> = swap_ids.iter().collect();
    if distinct.len() != swap_ids.len() || swap_ids.iter().any(|id| by_id.contains_key(id)) {
        return Err(bad("clothing.swapInvalid", json!({})));
    }
    let mut swaps: HashMap<String, ItemRec> = HashMap::new();
    for id in &swap_ids {
        let swap = load_item(&mut tx, user, id, ISSUE).await?;
        swaps.insert(swap.id.to_string(), swap);
    }
    let swap_uuids: Vec<Uuid> = swaps.values().map(|s| s.id).collect();
    let swap_blocked: HashMap<String, bool> = item_dtos(auth, &swap_uuids)
        .await?
        .iter()
        .map(|d| {
            (
                d.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
                d.get("blockedBy").and_then(Value::as_array).is_some_and(|b| !b.is_empty()),
            )
        })
        .collect();
    for (item, id) in items.iter().zip(&order) {
        let entry = &by_id[id];
        let number = &item.inventory_number;
        if let Some(swap_id) = &entry.swap_item_id {
            if !entry.laundry || entry.retire {
                return Err(bad("clothing.swapOnlyForLaundry", json!({ "number": number })));
            }
            let swap = swaps.get(swap_id.to_lowercase().as_str());
            if swap.is_none_or(|s| s.status != "stock" || s.article_key != item.article_key || *swap_blocked.get(&s.id.to_string()).unwrap_or(&false)) {
                return Err(bad(
                    "clothing.swapInvalid",
                    json!({ "number": swap.map(|s| s.inventory_number.clone()).unwrap_or_else(|| number.clone()) }),
                ));
            }
        }
        if item.status != "issued" || item.holder_id.is_none() {
            return Err(bad("clothing.notIssued", json!({ "number": number })));
        }
        if item.issued_on.as_deref().is_some_and(|on| date < on) {
            return Err(bad("clothing.returnBeforeIssue", json!({ "number": number })));
        }
        if entry.laundry && !entry.retire && !textile.contains(&item.article_key) {
            return Err(bad("clothing.notTextile", json!({ "number": number })));
        }
        // Taking a piece out of use is managing the stock, as with `retire`.
        if entry.retire {
            require_in(user, MANAGE, &item.department_id)?;
        }
    }
    let recorded_at = Utc::now();
    for (item, id) in items.iter().zip(&order) {
        let entry = &by_id[id];
        insert_issue(
            &mut tx,
            user,
            NewIssue {
                person_id: item.holder_id.as_deref().unwrap_or_default(),
                kind: "return",
                article_key: &item.article_key,
                item_id: Some(item.id),
                inventory_number: Some(&item.inventory_number),
                size: &item.size,
                quantity: 1,
                date,
                notes,
                retire: entry.retire,
                laundry: entry.laundry && !entry.retire,
            },
            recorded_at,
        )
        .await?;
        let person = item.holder_id.clone().unwrap_or_default();
        set_item_state_swap(&mut tx, &actor, item.id, if entry.retire { "retired" } else { "stock" }, None, None, Some(None)).await?;
        if let Some(swap) = entry.swap_item_id.as_ref().and_then(|id| swaps.get(id.to_lowercase().as_str())) {
            let item_link = item.id.to_string();
            set_item_state_swap(&mut tx, &actor, swap.id, "issued", Some(&person), Some(date), Some(Some(&item_link))).await?;
            insert_issue(
                &mut tx,
                user,
                NewIssue {
                    person_id: &person,
                    kind: "issue",
                    article_key: &swap.article_key,
                    item_id: Some(swap.id),
                    inventory_number: Some(&swap.inventory_number),
                    size: &swap.size,
                    quantity: 1,
                    date,
                    notes,
                    retire: false,
                    laundry: false,
                },
                recorded_at,
            )
            .await?;
        }
    }
    tx.commit().await?;
    let mut uuids: Vec<Uuid> = items.iter().map(|i| i.id).collect();
    uuids.extend(order.iter().filter_map(|id| by_id[id].swap_item_id.as_ref().and_then(|s| swaps.get(s.to_lowercase().as_str())).map(|s| s.id)));
    item_dtos(auth, &uuids).await
}

#[derive(Deserialize)]
struct FinishLaundryBody {
    date: String,
    #[serde(default)]
    notes: String,
}

/// The washed piece is back: it is issued to the person who holds its swap garment, and the swap garment goes back
/// into stock. Returns both pieces (Nest `finishLaundry`).
async fn finish_laundry(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let body: FinishLaundryBody = parse_body(body)?;
    check_date("date", &body.date)?;
    let notes = text("notes", &body.notes, 500)?;
    let swap = {
        let mut conn = auth.db.pool.acquire().await?;
        load_item(&mut conn, &user, &id, ISSUE).await?;
        let row = sqlx::query("select id, holder_id from clothing.item where swap_for_id = $1 and status = 'issued'")
            .bind(&id.to_lowercase())
            .fetch_optional(&mut *conn)
            .await?;
        let Some(row) = row else { return Err(bad("clothing.noSwap", json!({}))) };
        let holder: Option<String> = row.get("holder_id");
        let Some(holder) = holder else { return Err(bad("clothing.noSwap", json!({}))) };
        let swap = load_item(&mut conn, &user, &row.get::<Uuid, _>("id").to_string(), ISSUE).await?;
        (swap, holder)
    };
    let (swap, holder) = swap;
    if swap.issued_on.as_deref().is_some_and(|on| body.date.as_str() < on) {
        return Err(bad("clothing.returnBeforeIssue", json!({ "number": swap.inventory_number })));
    }
    let mut washed = issue_pieces(
        &auth,
        &user,
        IssueInput {
            person_id: holder,
            date: body.date.clone(),
            notes: notes.clone(),
            accept_overdue_inspection: false,
            item_ids: vec![id],
        },
    )
    .await?;
    let back = return_pieces(
        &auth,
        &user,
        &body.date,
        &notes,
        vec![ReturnEntry { item_id: swap.id.to_string(), retire: false, laundry: false, swap_item_id: None }],
    )
    .await?;
    washed.extend(back);
    ok(json!(washed))
}

fn return_input(body: &ReturnBody, single: bool) -> ApiResult<(String, String)> {
    check_date("date", &body.date)?;
    if !single {
        if body.items.is_empty() || body.items.len() > 100 {
            return Err(invalid("items", "Expected between 1 and 100 items"));
        }
        for (i, entry) in body.items.iter().enumerate() {
            parse_uuid(&format!("items.{i}.itemId"), &entry.item_id)?;
            if let Some(swap) = &entry.swap_item_id {
                parse_uuid(&format!("items.{i}.swapItemId"), swap)?;
            }
        }
    }
    Ok((body.date.clone(), text("notes", &body.notes, 500)?))
}

async fn return_item(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let body: ReturnBody = parse_body(body)?;
    let (date, notes) = return_input(&body, true)?;
    let entry = ReturnEntry { item_id: id, retire: body.retire, laundry: body.laundry, swap_item_id: None };
    let items = return_pieces(&auth, &user, &date, &notes, vec![entry]).await?;
    ok(items.into_iter().next().unwrap_or(Value::Null))
}

async fn return_many(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let body: ReturnBody = parse_body(body)?;
    let (date, notes) = return_input(&body, false)?;
    ok(json!(return_pieces(&auth, &user, &date, &notes, body.items).await?))
}

/// Takes a piece in stock out of use.
async fn retire_item(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, MANAGE).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let item = load_item(&mut tx, &user, &id, MANAGE).await?;
    if item.status != "stock" {
        return Err(bad("clothing.notInStock", json!({ "status": item.status })));
    }
    set_item_state(&mut tx, &actor, item.id, "retired", None, None).await?;
    tx.commit().await?;
    ok(one_item_dto(&auth, item.id).await?)
}

// ----- washing and inspections -----

/// Washing and inspections of a piece are recorded after its purchase.
fn not_before_purchase(item: &ItemRec, date: &str) -> ApiResult<()> {
    if let Some(purchased) = &item.purchased_on {
        if date < purchased.as_str() {
            return Err(bad(
                "clothing.dateBeforePurchase",
                json!({ "number": item.inventory_number, "purchasedOn": purchased }),
            ));
        }
    }
    Ok(())
}

fn care_dto(r: &PgRow) -> Value {
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "itemId": r.get::<Uuid, _>("item_id").to_string(),
        "kind": r.get::<String, _>("kind"),
        "date": r.get::<String, _>("date"),
        "place": r.get::<String, _>("place"),
        "notes": r.get::<String, _>("notes"),
        "recordedBy": r.get::<String, _>("recorded_by"),
        "recordedById": r.get::<Option<String>, _>("recorded_by_id"),
        "cancelledAt": r.get::<Option<DateTime<Utc>>, _>("cancelled_at").map(iso),
        "cancelledBy": r.get::<Option<String>, _>("cancelled_by"),
        "cancelReason": r.get::<String, _>("cancel_reason"),
    })
}

fn inspection_dto(r: &PgRow) -> Value {
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "itemId": r.get::<Uuid, _>("item_id").to_string(),
        "date": r.get::<String, _>("date"),
        "passed": r.get::<bool, _>("passed"),
        "inspector": r.get::<String, _>("inspector"),
        "notes": r.get::<String, _>("notes"),
        "recordedBy": r.get::<String, _>("recorded_by"),
        "recordedById": r.get::<Option<String>, _>("recorded_by_id"),
        "cancelledAt": r.get::<Option<DateTime<Utc>>, _>("cancelled_at").map(iso),
        "cancelledBy": r.get::<Option<String>, _>("cancelled_by"),
        "cancelReason": r.get::<String, _>("cancel_reason"),
    })
}

const CARE_COLS: &str = "id, item_id, kind, date, place, notes, recorded_by, recorded_by_id, cancelled_at, cancelled_by, cancel_reason";
const INSPECTION_COLS: &str = "id, item_id, date, passed, inspector, notes, recorded_by, recorded_by_id, cancelled_at, cancelled_by, cancel_reason";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CareBody {
    item_ids: Vec<String>,
    kind: String,
    date: String,
    #[serde(default)]
    place: String,
    #[serde(default)]
    notes: String,
}

/// Washing or impregnation of several textile pieces at once.
async fn record_care(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let body: CareBody = parse_body(body)?;
    if body.item_ids.is_empty() {
        return Err(invalid("itemIds", "Too small: expected array to have >=1 items"));
    }
    let item_ids: Vec<Uuid> = body
        .item_ids
        .iter()
        .enumerate()
        .map(|(i, id)| parse_uuid(&format!("itemIds.{i}"), id))
        .collect::<ApiResult<_>>()?;
    if body.kind != "wash" && body.kind != "impregnation" {
        return Err(invalid("kind", "Invalid option: expected one of \"wash\"|\"impregnation\""));
    }
    check_date("date", &body.date)?;
    let place = text("place", &body.place, 500)?;
    let notes = text("notes", &body.notes, 500)?;
    not_future(&body.date)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let sql = format!("select {ITEM_COLS} from clothing.item where id = any($1) order by array_position($1, id) for update");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(&item_ids).fetch_all(&mut *tx).await?;
    let unique: HashSet<&Uuid> = item_ids.iter().collect();
    if rows.len() != unique.len() {
        return Err(bad("clothing.unknownItem", json!({})));
    }
    let textile: HashSet<String> = sqlx::query_scalar("select key from clothing.article where textile")
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
    let items: Vec<ItemRec> = rows.iter().map(ItemRec::from_row).collect();
    for item in &items {
        require_in(&user, ISSUE, &item.department_id)?;
        if !textile.contains(&item.article_key) {
            return Err(bad("clothing.notTextile", json!({ "number": item.inventory_number })));
        }
        if item.status == "retired" {
            return Err(bad("clothing.retired", json!({ "number": item.inventory_number })));
        }
        not_before_purchase(item, &body.date)?;
    }
    let mut out = Vec::new();
    for item in &items {
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into clothing.care
               (id, item_id, kind, date, place, notes, recorded_by, recorded_by_id, cancelled_at, cancelled_by, cancel_reason)
               values ($1, $2, $3, $4, $5, $6, $7, $8, null, null, '')"#,
        )
        .bind(id)
        .bind(item.id)
        .bind(&body.kind)
        .bind(&body.date)
        .bind(&place)
        .bind(&notes)
        .bind(&user.display_name)
        .bind(user.id.to_string())
        .execute(&mut *tx)
        .await?;
        history::record_created_skipping(&mut tx, &actor, CARE, id, Some(HistoryParent::new(ITEM, item.id)), &[("itemId", "item")], &["cancelledAt", "cancelledBy"]).await?;
        let sql = format!("select {CARE_COLS} from clothing.care where id = $1");
        out.push(care_dto(&sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id).fetch_one(&mut *tx).await?));
    }
    tx.commit().await?;
    created(json!(out))
}

struct InspectionEntry {
    item_id: String,
    passed: bool,
    notes: String,
}

/// Inspections of several pieces, one result each. A failed inspection blocks the piece until one is passed.
async fn record_inspections(
    auth: &AuthState,
    user: &AuthedUser,
    date: &str,
    inspector: &str,
    entries: Vec<InspectionEntry>,
) -> ApiResult<Vec<Value>> {
    not_future(date)?;
    let actor = HistoryActor::from(user);
    let mut tx = auth.db.pool.begin().await?;
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, InspectionEntry> = HashMap::new();
    for entry in entries {
        if !by_id.contains_key(&entry.item_id) {
            order.push(entry.item_id.clone());
        }
        by_id.insert(entry.item_id.clone(), entry);
    }
    let mut items = Vec::new();
    for id in &order {
        items.push(load_item(&mut tx, user, id, ISSUE).await?);
    }
    for item in &items {
        if item.status == "retired" {
            return Err(bad("clothing.retired", json!({ "number": item.inventory_number })));
        }
        not_before_purchase(item, date)?;
    }
    let mut out = Vec::new();
    for (item, key) in items.iter().zip(&order) {
        let entry = &by_id[key];
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into clothing.inspection
               (id, item_id, date, passed, inspector, notes, recorded_by, recorded_by_id, cancelled_at, cancelled_by, cancel_reason)
               values ($1, $2, $3, $4, $5, $6, $7, $8, null, null, '')"#,
        )
        .bind(id)
        .bind(item.id)
        .bind(date)
        .bind(entry.passed)
        .bind(inspector)
        .bind(&entry.notes)
        .bind(&user.display_name)
        .bind(user.id.to_string())
        .execute(&mut *tx)
        .await?;
        history::record_created_skipping(&mut tx, &actor, INSPECTION, id, Some(HistoryParent::new(ITEM, item.id)), &[("itemId", "item")], &["cancelledAt", "cancelledBy"]).await?;
        let sql = format!("select {INSPECTION_COLS} from clothing.inspection where id = $1");
        out.push(inspection_dto(&sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id).fetch_one(&mut *tx).await?));
    }
    tx.commit().await?;
    Ok(out)
}

#[derive(Deserialize)]
struct InspectionBody {
    date: String,
    passed: bool,
    #[serde(default)]
    inspector: String,
    #[serde(default)]
    notes: String,
}

async fn inspect(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let body: InspectionBody = parse_body(body)?;
    check_date("date", &body.date)?;
    let inspector = text("inspector", &body.inspector, 500)?;
    let notes = text("notes", &body.notes, 500)?;
    let entry = InspectionEntry { item_id: id, passed: body.passed, notes };
    let out = record_inspections(&auth, &user, &body.date, &inspector, vec![entry]).await?;
    created(out.into_iter().next().unwrap_or(Value::Null))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InspectionResult {
    item_id: String,
    passed: bool,
    #[serde(default)]
    notes: String,
}

#[derive(Deserialize)]
struct InspectionsBody {
    date: String,
    #[serde(default)]
    inspector: String,
    results: Vec<InspectionResult>,
}

async fn inspect_many(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let body: InspectionsBody = parse_body(body)?;
    check_date("date", &body.date)?;
    let inspector = text("inspector", &body.inspector, 500)?;
    if body.results.is_empty() || body.results.len() > 1000 {
        return Err(invalid("results", "Expected between 1 and 1000 results"));
    }
    let mut entries = Vec::new();
    for (i, r) in body.results.iter().enumerate() {
        parse_uuid(&format!("results.{i}.itemId"), &r.item_id)?;
        entries.push(InspectionEntry {
            item_id: r.item_id.clone(),
            passed: r.passed,
            notes: text(&format!("results.{i}.notes"), &r.notes, 500)?,
        });
    }
    created(json!(record_inspections(&auth, &user, &body.date, &inspector, entries).await?))
}

// ----- cancelling wrong entries -----

/// Who recorded an entry and whether it was cancelled.
struct Recorded {
    recorded_by_id: Option<String>,
    cancelled: bool,
}

/// The one who recorded an entry may cancel it, as may those managing the clothing store of the department.
fn assert_may_cancel(user: &AuthedUser, entry: &Recorded, department_ids: &[String]) -> ApiResult<()> {
    if entry.cancelled {
        return Err(conflict("clothing.alreadyCancelled", json!({})));
    }
    let own = entry.recorded_by_id.as_deref() == Some(user.id.to_string().as_str())
        && (is_brigade(user, ISSUE) || department_ids.iter().any(|d| can_in(user, ISSUE, d)));
    let manager = is_brigade(user, MANAGE) || department_ids.iter().any(|d| can_in(user, MANAGE, d));
    if !own && !manager {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "clothing.notOwnEntry"));
    }
    Ok(())
}

async fn mark_cancelled(conn: &mut PgConnection, table: &str, id: Uuid, user: &AuthedUser, reason: &str) -> ApiResult<()> {
    let sql = format!("update {table} set cancelled_at = now(), cancelled_by = $2, cancel_reason = $3 where id = $1");
    sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(id)
        .bind(&user.display_name)
        .bind(reason)
        .execute(conn)
        .await?;
    Ok(())
}

/// Care / inspection of a piece: readable item → permission check → cancel with history.
async fn cancel_of_item(
    auth: &AuthState,
    user: &AuthedUser,
    table: &str,
    entity: &str,
    cols: &str,
    id: &str,
    reason: &str,
    dto: fn(&PgRow) -> Value,
) -> ApiResult<Value> {
    let id = Uuid::parse_str(id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(user);
    let mut tx = auth.db.pool.begin().await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "select e.item_id, e.recorded_by_id, e.cancelled_at is not null as cancelled, i.department_id \
         from {table} e join clothing.item i on i.id = e.item_id where e.id = $1 for update of e"
    )))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(not_found)?;
    let department: String = row.get("department_id");
    if !can_in(user, READ, &department) {
        return Err(not_found());
    }
    let item_id: Uuid = row.get("item_id");
    assert_may_cancel(
        user,
        &Recorded { recorded_by_id: row.get("recorded_by_id"), cancelled: row.get("cancelled") },
        &[department],
    )?;
    let before = history::load_fields(&mut tx, entity, id, &[("itemId", "item")], &[]).await?.unwrap_or_default();
    mark_cancelled(&mut tx, table, id, user, reason).await?;
    history::record_updated(&mut tx, &actor, entity, id, Some(HistoryParent::new(ITEM, item_id)), &before, &[("itemId", "item")]).await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("select {cols} from {table} where id = $1"))).bind(id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(dto(&row))
}

async fn cancel_care(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let reason = reason(body)?;
    ok(cancel_of_item(&auth, &user, "clothing.care", CARE, CARE_COLS, &id, &reason, care_dto).await?)
}

async fn cancel_inspection(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let reason = reason(body)?;
    ok(cancel_of_item(&auth, &user, "clothing.inspection", INSPECTION, INSPECTION_COLS, &id, &reason, inspection_dto).await?)
}

/// Cancels a consumable handed out, or the last issue or return of a piece: cancelling the issue puts the piece back
/// into stock, cancelling the return gives it back to the person.
async fn cancel_issue(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let reason = reason(body)?;
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let sql = format!("select {ISSUE_COLS} from clothing.issue where id = $1 for update");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id).fetch_optional(&mut *tx).await?.ok_or_else(not_found)?;
    let person_id: String = row.get("person_id");
    let kind: String = row.get("kind");
    let item_id: Option<String> = row.get("item_id");
    let recorded = Recorded {
        recorded_by_id: row.get("recorded_by_id"),
        cancelled: row.get::<Option<DateTime<Utc>>, _>("cancelled_at").is_some(),
    };
    match item_id {
        None => {
            let person = load_person(&mut tx, &person_id).await?;
            if !can_for_person(&user, READ, &person) {
                return Err(not_found());
            }
            assert_may_cancel(&user, &recorded, &person.department_ids)?;
        }
        Some(item_id) => {
            let item = load_item(&mut tx, &user, &item_id, READ).await?;
            assert_may_cancel(&user, &recorded, std::slice::from_ref(&item.department_id))?;
            // Records of the piece in the order they were recorded; only the last one may be cancelled.
            let records = sqlx::query(
                r#"select id, kind, date, retire from clothing.issue
                   where item_id = $1 and cancelled_at is null order by recorded_at asc, id asc"#,
            )
            .bind(&item_id)
            .fetch_all(&mut *tx)
            .await?;
            let last_id: Option<Uuid> = records.last().map(|r| r.get("id"));
            if last_id != Some(id) {
                return Err(conflict("clothing.notLastEntry", json!({})));
            }
            if kind == "issue" {
                if item.status != "issued" || item.holder_id.as_deref() != Some(person_id.as_str()) {
                    return Err(conflict("clothing.notLastEntry", json!({})));
                }
                set_item_state(&mut tx, &actor, item.id, "stock", None, None).await?;
            } else {
                let retire: bool = row.get("retire");
                if !(item.status == "stock" || (item.status == "retired" && retire)) {
                    return Err(conflict("clothing.notLastEntry", json!({})));
                }
                // The piece goes back to the person: only to whom it could be issued now.
                recipient(&auth.db.pool, &mut tx, &user, &person_id).await?;
                let record_date: String = row.get("date");
                let issued_on = records
                    .iter()
                    .rev()
                    .find(|r| r.get::<String, _>("kind") == "issue")
                    .map(|r| r.get::<String, _>("date"))
                    .unwrap_or(record_date);
                set_item_state(&mut tx, &actor, item.id, "issued", Some(&person_id), Some(&issued_on)).await?;
            }
        }
    }
    mark_cancelled(&mut tx, "clothing.issue", id, &user, &reason).await?;
    let dto = issue_by_id(&mut tx, id).await?;
    tx.commit().await?;
    ok(dto)
}

// ----- consumables -----

/// Counter of a consumable in one size: received (and corrected) minus handed out, for the whole brigade.
async fn counter(conn: &mut PgConnection, article_key: &str, size: &str) -> ApiResult<i64> {
    let received: i64 = sqlx::query_scalar(
        "select coalesce(sum(quantity), 0)::bigint from clothing.consumable_receipt where article_key = $1 and size = $2",
    )
    .bind(article_key)
    .bind(size)
    .fetch_one(&mut *conn)
    .await?;
    let handed_out: i64 = sqlx::query_scalar(
        r#"select coalesce(sum(quantity), 0)::bigint from clothing.issue
           where kind = 'issue' and item_id is null and cancelled_at is null and article_key = $1 and size = $2"#,
    )
    .bind(article_key)
    .bind(size)
    .fetch_one(conn)
    .await?;
    Ok(received - handed_out)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConsumableIssueBody {
    person_id: String,
    article_key: String,
    #[serde(default)]
    size: String,
    #[serde(default = "one")]
    quantity: i64,
    date: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    accept_low_stock: bool,
}

fn one() -> i64 {
    1
}

/// Handing out consumables (caps, gloves); only recorded in the person's history.
async fn issue_consumable(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let body: ConsumableIssueBody = parse_body(body)?;
    let person_id = parse_uuid("personId", &body.person_id)?.to_string();
    if body.article_key.is_empty() {
        return Err(invalid("articleKey", "Too small: expected string to have >=1 characters"));
    }
    let size = text("size", &body.size, 500)?;
    if !(1..=100).contains(&body.quantity) {
        return Err(invalid("quantity", "Expected a whole number between 1 and 100"));
    }
    check_date("date", &body.date)?;
    let notes = text("notes", &body.notes, 500)?;
    let mut tx = auth.db.pool.begin().await?;
    let article = article_by_key(&mut tx, &body.article_key).await?;
    if article.kind != "consumable" {
        return Err(bad("clothing.inventoried", json!({})));
    }
    if !article.active {
        return Err(bad("clothing.articleInactive", json!({})));
    }
    assert_consumable_size(&article, &size)?;
    not_future(&body.date)?;
    let person = recipient(&auth.db.pool, &mut tx, &user, &person_id).await?;
    // Only a store that keeps a counter for the article (any receipt) warns; handing out stays possible when confirmed.
    if !body.accept_low_stock {
        let has_receipts: bool =
            sqlx::query_scalar("select exists(select 1 from clothing.consumable_receipt where article_key = $1)")
                .bind(&article.key)
                .fetch_one(&mut *tx)
                .await?;
        if has_receipts {
            let available = counter(&mut tx, &article.key, &size).await?;
            if available < body.quantity {
                return Err(conflict("clothing.stockInsufficient", json!({ "available": available })));
            }
        }
    }
    let id = insert_issue(
        &mut tx,
        &user,
        NewIssue {
            person_id: &person.id,
            kind: "issue",
            article_key: &article.key,
            item_id: None,
            inventory_number: None,
            size: &size,
            quantity: body.quantity as i32,
            date: &body.date,
            notes: &notes,
            retire: false,
            laundry: false,
        },
        Utc::now(),
    )
    .await?;
    let dto = issue_by_id(&mut tx, id).await?;
    tx.commit().await?;
    created(dto)
}

/// Receipts and counts: `clothing.manage` (anywhere), a consumable article, its size, no future date.
async fn consumable_check(conn: &mut PgConnection, user: &AuthedUser, key: &str, size: &str, date: &str) -> ApiResult<ArticleRec> {
    if grant(user, MANAGE).is_none() {
        return Err(forbidden(MANAGE));
    }
    let article = article_by_key(conn, key).await?;
    if article.kind != "consumable" {
        return Err(bad("clothing.inventoried", json!({})));
    }
    assert_consumable_size(&article, size)?;
    not_future(date)?;
    Ok(article)
}

async fn insert_receipt(
    conn: &mut PgConnection,
    user: &AuthedUser,
    article_key: &str,
    size: &str,
    quantity: i32,
    counted: Option<i32>,
    date: &str,
    notes: &str,
) -> ApiResult<()> {
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into clothing.consumable_receipt
           (id, article_key, size, quantity, counted, date, notes, recorded_by, recorded_at)
           values ($1, $2, $3, $4, $5, $6, $7, $8, now())"#,
    )
    .bind(id)
    .bind(article_key)
    .bind(size)
    .bind(quantity)
    .bind(counted)
    .bind(date)
    .bind(notes)
    .bind(&user.display_name)
    .execute(&mut *conn)
    .await?;
    history::record_created_skipping(conn, &HistoryActor::from(user), RECEIPT, id, None, &[], &[]).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReceiptBody {
    article_key: String,
    #[serde(default)]
    size: String,
    quantity: i64,
    date: String,
    #[serde(default)]
    notes: String,
}

/// Consumables received into the store; returns the new stock.
async fn receive_consumable(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, MANAGE).await?;
    let body: ReceiptBody = parse_body(body)?;
    if body.article_key.is_empty() {
        return Err(invalid("articleKey", "Too small: expected string to have >=1 characters"));
    }
    let size = text("size", &body.size, 500)?;
    if !(1..=10_000).contains(&body.quantity) {
        return Err(invalid("quantity", "Expected a whole number between 1 and 10000"));
    }
    check_date("date", &body.date)?;
    let notes = text("notes", &body.notes, 500)?;
    let mut tx = auth.db.pool.begin().await?;
    consumable_check(&mut tx, &user, &body.article_key, &size, &body.date).await?;
    insert_receipt(&mut tx, &user, &body.article_key, &size, body.quantity as i32, None, &body.date, &notes).await?;
    tx.commit().await?;
    created(super::stock_for_user(&auth, &user, None).await?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CountBody {
    article_key: String,
    #[serde(default)]
    size: String,
    counted: i64,
    date: String,
    #[serde(default)]
    notes: String,
}

/// Counted in the store: sets the counter of a consumable to the count (the difference is recorded with the count).
async fn count_consumable(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, MANAGE).await?;
    let body: CountBody = parse_body(body)?;
    if body.article_key.is_empty() {
        return Err(invalid("articleKey", "Too small: expected string to have >=1 characters"));
    }
    let size = text("size", &body.size, 500)?;
    if !(0..=100_000).contains(&body.counted) {
        return Err(invalid("counted", "Expected a whole number between 0 and 100000"));
    }
    check_date("date", &body.date)?;
    let notes = text("notes", &body.notes, 500)?;
    let mut tx = auth.db.pool.begin().await?;
    consumable_check(&mut tx, &user, &body.article_key, &size, &body.date).await?;
    let quantity = body.counted - counter(&mut tx, &body.article_key, &size).await?;
    insert_receipt(&mut tx, &user, &body.article_key, &size, quantity as i32, Some(body.counted as i32), &body.date, &notes).await?;
    tx.commit().await?;
    created(super::stock_for_user(&auth, &user, None).await?)
}

// ----- persons -----

/// Pieces a person holds, the history of issues and returns and the sizes (person file tab, "my area").
async fn person_clothing(auth: &AuthState, user: &AuthedUser, person_id: &str) -> ApiResult<Value> {
    let mut conn = auth.db.pool.acquire().await?;
    let person = load_person(&mut conn, person_id).await?;
    let own = user.person_id.as_deref() == Some(person_id) && grant(user, SELF).is_some();
    if !own && !can_for_person(user, READ, &person) {
        return Err(not_found());
    }
    // Nest `personClothing`: own tab skips Art. 18; otherwise `assertNotRestricted` (step-up aware).
    if !own {
        assert_not_restricted(auth, user, person_id).await?;
    }
    let sql = format!(
        "select {ITEM_COLS} from clothing.item where holder_id = $1 and status = 'issued' order by article_key"
    );
    let item_rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(&person.id).fetch_all(&mut *conn).await?;
    let items = super::to_item_dtos(auth, item_rows).await?;
    let sql = format!("select {ISSUE_COLS} from clothing.issue where person_id = $1 order by date desc, recorded_at desc");
    let history: Vec<Value> = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(&person.id)
        .fetch_all(&mut *conn)
        .await?
        .iter()
        .map(issue_dto)
        .collect();
    let sizes: Option<Value> = sqlx::query_scalar("select sizes from clothing.size_profile where person_id = $1")
        .bind(&person.id)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(json!({ "items": items, "history": history, "sizes": sizes.unwrap_or_else(|| json!({})) }))
}

async fn person_clothing_route(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(person_id): Path<String>) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    ok(person_clothing(&auth, &user, &person_id).await?)
}

/// "My area": the own protective equipment.
async fn me(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, SELF).await?;
    let Some(person_id) = user.person_id.clone() else {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "clothing.noPerson"));
    };
    ok(person_clothing(&auth, &user, &person_id).await?)
}

/// A piece with its care, inspections and issue history.
async fn item_detail(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let uuid = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let department: Option<String> = sqlx::query_scalar("select department_id from clothing.item where id = $1")
        .bind(uuid)
        .fetch_optional(&mut *conn)
        .await?;
    match department {
        Some(department) if can_in(&user, READ, &department) => {}
        _ => return Err(not_found()),
    }
    let mut dto = one_item_dto(&auth, uuid).await?;
    let care: Vec<Value> = sqlx::query(sqlx::AssertSqlSafe(format!("select {CARE_COLS} from clothing.care where item_id = $1 order by date desc, id desc")))
        .bind(uuid)
        .fetch_all(&mut *conn)
        .await?
        .iter()
        .map(care_dto)
        .collect();
    let inspections: Vec<Value> =
        sqlx::query(sqlx::AssertSqlSafe(format!("select {INSPECTION_COLS} from clothing.inspection where item_id = $1 order by date desc, id desc")))
            .bind(uuid)
            .fetch_all(&mut *conn)
            .await?
            .iter()
            .map(inspection_dto)
            .collect();
    let history: Vec<Value> = sqlx::query(sqlx::AssertSqlSafe(format!(
        "select {ISSUE_COLS} from clothing.issue where item_id = $1 order by date desc, recorded_at desc"
    )))
    .bind(uuid.to_string())
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(issue_dto)
    .collect();
    if let Some(map) = dto.as_object_mut() {
        map.insert("care".into(), json!(care));
        map.insert("inspections".into(), json!(inspections));
        map.insert("history".into(), json!(history));
    }
    ok(dto)
}

#[derive(Deserialize)]
struct SizesBody {
    sizes: BTreeMap<String, String>,
}

/// Clothing sizes of a person by article key; empty sizes and unknown articles are removed. A size must be one of the
/// article's sizes, unless it is the one stored before.
async fn set_sizes(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(person_id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, ISSUE).await?;
    let body: SizesBody = parse_body(body)?;
    let mut requested = BTreeMap::new();
    for (key, size) in &body.sizes {
        requested.insert(key.clone(), text(&format!("sizes.{key}"), size, 20)?);
    }
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let person = load_person(&mut tx, &person_id).await?;
    if !can_for_person(&user, ISSUE, &person) {
        return Err(forbidden(ISSUE));
    }
    let rows = sqlx::query("select key, sizes from clothing.article").fetch_all(&mut *tx).await?;
    let articles: HashMap<String, Vec<String>> = rows.into_iter().map(|r| (r.get("key"), string_list(r.get("sizes")))).collect();
    let profile = sqlx::query("select id, sizes from clothing.size_profile where person_id = $1 for update")
        .bind(&person.id)
        .fetch_optional(&mut *tx)
        .await?;
    let stored: Value = profile.as_ref().map(|r| r.get("sizes")).unwrap_or_else(|| json!({}));
    let sizes: BTreeMap<String, String> = requested
        .into_iter()
        .filter(|(key, size)| !size.is_empty() && articles.contains_key(key))
        .collect();
    for (key, size) in &sizes {
        let article_sizes = &articles[key];
        if !article_sizes.is_empty()
            && !article_sizes.contains(size)
            && stored.get(key).and_then(Value::as_str) != Some(size.as_str())
        {
            return Err(bad("clothing.unknownSize", json!({ "articleKey": key, "size": size })));
        }
    }
    match profile {
        Some(row) => {
            let id: Uuid = row.get("id");
            let before = history::load_fields(&mut tx, SIZE_PROFILE, id, &[], &[]).await?.unwrap_or_default();
            sqlx::query("update clothing.size_profile set sizes = $2 where id = $1")
                .bind(id)
                .bind(json!(sizes))
                .execute(&mut *tx)
                .await?;
            if history::record_updated(&mut tx, &actor, SIZE_PROFILE, id, None, &before, &[]).await? {
                history::bump_version(&mut tx, SIZE_PROFILE, id).await?;
            }
        }
        None => {
            let id = Uuid::now_v7();
            sqlx::query("insert into clothing.size_profile (id, person_id, sizes, version) values ($1, $2, $3, 1)")
                .bind(id)
                .bind(&person.id)
                .bind(json!(sizes))
                .execute(&mut *tx)
                .await?;
            history::record_created_skipping(&mut tx, &actor, SIZE_PROFILE, id, None, &[], &[]).await?;
        }
    }
    tx.commit().await?;
    ok(person_clothing(&auth, &user, &person_id).await?)
}
