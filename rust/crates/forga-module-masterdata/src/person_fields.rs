//! Optional person fields (Nest `PersonFieldsController`): state listing and clearing switched-off values.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use serde_json::{json, Value};

use crate::common::audit;
use crate::persons_write::disabled_fields;

const MANAGE: &str = "masterdata.settings.manage";

/// Nest `OPTIONAL_PERSON_FIELDS` (camelCase API keys).
const OPTIONAL_FIELDS: &[(&str, &str)] = &[
    ("salutation", "salutation"),
    ("title", "title"),
    ("nickname", "nickname"),
    ("birthPlace", "birth_place"),
    ("gender", "gender"),
    ("phonePrivate", "phone_private"),
    ("phoneWork", "phone_work"),
    ("employer", "employer"),
    ("bank", "bank"),
    ("notes", "notes"),
];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/masterdata/person-fields", get(states))
        .route("/api/masterdata/person-fields/clear", post(clear))
        .with_state(auth)
}

fn empty_sql(field: &str) -> (&'static str, Option<&'static str>) {
    match field {
        "gender" => ("<>", Some("'unspecified'")),
        "employer" | "bank" => ("is not", None),
        _ => ("<>", Some("''")),
    }
}

fn empty_update(field: &str) -> &'static str {
    match field {
        "gender" => "'unspecified'",
        "employer" | "bank" => "null",
        _ => "''",
    }
}

async fn stored_count(auth: &AuthState, column: &str, field: &str) -> ApiResult<i64> {
    let (op, empty) = empty_sql(field);
    let sql = if let Some(empty) = empty {
        format!("select count(*) from masterdata.person where {column} {op} {empty}")
    } else {
        format!("select count(*) from masterdata.person where {column} {op} null")
    };
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str())).fetch_one(&auth.db.pool).await?)
}

/// `GET /api/masterdata/person-fields`
async fn states(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, MANAGE).await?;
    let disabled = disabled_fields(&auth).await?;
    let mut items = Vec::with_capacity(OPTIONAL_FIELDS.len());
    for (api, column) in OPTIONAL_FIELDS {
        let stored = stored_count(&auth, column, api).await?;
        items.push(json!({
            "field": api,
            "enabled": !disabled.contains(*api),
            "stored": stored,
        }));
    }
    Ok(Json(Value::Array(items)))
}

/// `POST /api/masterdata/person-fields/clear`
async fn clear(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, MANAGE).await?;
    let fields: Vec<String> = body
        .get("fields")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let known: Vec<&str> = OPTIONAL_FIELDS.iter().map(|(api, _)| *api).collect();
    if fields.is_empty() || fields.iter().any(|f| !known.contains(&f.as_str())) {
        return Err(forga_core::error::ForgaError::bad_request("validation.failed"));
    }
    let disabled = disabled_fields(&auth).await?;
    let enabled: Vec<&str> = fields.iter().map(String::as_str).filter(|f| !disabled.contains(*f)).collect();
    if !enabled.is_empty() {
        return Err(forga_core::error::ForgaError::bad_request("masterdata.fieldEnabled")
            .with_params(json!({ "fields": enabled })));
    }
    let mut counts = serde_json::Map::new();
    let mut tx = auth.db.pool.begin().await?;
    for field in fields.iter().cloned().collect::<std::collections::HashSet<_>>() {
        let column = OPTIONAL_FIELDS
            .iter()
            .find(|(api, _)| *api == field)
            .map(|(_, c)| *c)
            .unwrap();
        let (op, empty) = empty_sql(&field);
        let update = empty_update(&field);
        let sql = if let Some(empty) = empty {
            format!("update masterdata.person set {column} = {update} where {column} {op} {empty}")
        } else {
            format!("update masterdata.person set {column} = {update} where {column} {op} null")
        };
        let result = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).execute(&mut *tx).await?;
        counts.insert(field.clone(), json!(result.rows_affected() as i64));
        sqlx::query(
            r#"update "core"."history" set "changes" = "changes" - $1::text
               where "entity" = 'masterdata.person' and jsonb_exists("changes", $1)"#,
        )
        .bind(&field)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        r#"delete from "core"."history"
           where "entity" = 'masterdata.person' and "action" = 'updated' and "changes" = '{}'::jsonb"#,
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let fields_list: Vec<String> = fields.iter().filter(|f| counts.contains_key(f.as_str())).cloned().collect::<Vec<_>>();
    audit(
        &auth.db.pool,
        &user,
        "masterdata.person-fields-cleared",
        json!({ "fields": fields_list, "counts": counts }),
    )
    .await?;
    Ok(Json(json!({ "counts": counts })))
}
