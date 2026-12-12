//! Audit log HTTP API (Nest `audit/audit.ts`).
//!
//! Reference resolution uses Nest `AuditReferenceRegistry` (`crate::audit_references`).

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::audit_references;
use crate::auth::AuthState;
use crate::error::ApiResult;
use crate::guard::{require_permission, require_user};
use crate::validate::{berlin_day_end, berlin_day_start};

const AUDIT_READ: &str = "core.audit.read";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/audit", get(list))
        .route("/api/core/audit/filters", get(filters))
        .with_state(auth)
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    limit: Option<String>,
    from: Option<String>,
    to: Option<String>,
    #[serde(rename = "userId")]
    user_id: Option<String>,
    action: Option<String>,
    q: Option<String>,
}

async fn list(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, AUDIT_READ).await?;

    let limit = query
        .limit
        .as_deref()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(200)
        .clamp(1, 1000);

    let mut sql = String::from(
        r#"select id, "timestamp", user_id, impersonator_id, action, details
           from core.audit where true"#,
    );
    let mut binds: Vec<Bind> = Vec::new();

    if let Some(from) = query.from.as_deref().filter(|d| regex_date(d)) {
        sql.push_str(&format!(" and \"timestamp\" >= ${}", binds.len() + 1));
        binds.push(Bind::Ts(berlin_day_start(from)?));
    }
    if let Some(to) = query.to.as_deref().filter(|d| regex_date(d)) {
        // Nest uses berlinDayAfter (exclusive); berlin_day_end is inclusive end — use start of next day.
        let end = berlin_day_end(to)? + chrono::Duration::milliseconds(1);
        sql.push_str(&format!(" and \"timestamp\" < ${}", binds.len() + 1));
        binds.push(Bind::Ts(end));
    }
    if let Some(user_id) = query.user_id.as_deref().filter(|s| !s.is_empty()) {
        sql.push_str(&format!(
            " and (user_id = ${0} or impersonator_id = ${0})",
            binds.len() + 1
        ));
        binds.push(Bind::Text(user_id.to_string()));
    }
    if let Some(action) = query.action.as_deref().filter(|s| !s.is_empty()) {
        if action.ends_with('.') {
            let escaped = action.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            sql.push_str(&format!(" and action like ${} escape '\\'", binds.len() + 1));
            binds.push(Bind::Text(format!("{escaped}%")));
        } else {
            sql.push_str(&format!(" and action = ${}", binds.len() + 1));
            binds.push(Bind::Text(action.to_string()));
        }
    }
    for word in crate::data_api::search_words(query.q.as_deref().unwrap_or("")) {
        let like = crate::data_api::like_word(&word);
        sql.push_str(&format!(
            " and (action ilike ${0} escape '\\' or details::text ilike ${0} escape '\\')",
            binds.len() + 1
        ));
        binds.push(Bind::Text(like));
    }
    sql.push_str(&format!(" order by \"timestamp\" desc limit ${}", binds.len() + 1));
    binds.push(Bind::I64(limit));

    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
    for b in &binds {
        q = match b {
            Bind::Ts(t) => q.bind(t),
            Bind::Text(s) => q.bind(s),
            Bind::I64(n) => q.bind(n),
        };
    }
    let rows = q.fetch_all(&auth.db.pool).await?;
    let mut name_ids = Vec::new();
    let mut resolve_input = Vec::with_capacity(rows.len());
    for r in &rows {
        if let Some(id) = r.get::<Option<String>, _>("user_id") {
            name_ids.push(id);
        }
        if let Some(id) = r.get::<Option<String>, _>("impersonator_id") {
            name_ids.push(id);
        }
        resolve_input.push((
            r.get::<String, _>("action"),
            r.get::<Value, _>("details"),
        ));
    }
    // Entries made with an API token name it (`viaTokenId` in the details); the name is resolved for display.
    let token_ids: Vec<Uuid> = rows
        .iter()
        .filter_map(|r| r.get::<Value, _>("details").get("viaTokenId").and_then(Value::as_str).and_then(|s| Uuid::parse_str(s).ok()))
        .collect();
    let token_names: std::collections::HashMap<String, String> = if token_ids.is_empty() {
        Default::default()
    } else {
        sqlx::query("select id::text as id, name from core.api_token where id = any($1)")
            .bind(&token_ids)
            .fetch_all(&auth.db.pool)
            .await?
            .into_iter()
            .map(|r| (r.get("id"), r.get("name")))
            .collect()
    };
    let (names, references) = tokio::try_join!(
        user_names(&auth, name_ids.into_iter()),
        audit_references::resolve(&auth, &user, &resolve_input)
    )?;

    let entries: Vec<Value> = rows
        .into_iter()
        .zip(references)
        .map(|(r, refs)| {
            let user_id: Option<String> = r.get("user_id");
            let impersonator_id: Option<String> = r.get("impersonator_id");
            let ts: DateTime<Utc> = r.get("timestamp");
            let details: Value = r.get("details");
            let via_token = details.get("viaTokenId").and_then(Value::as_str).map(str::to_string);
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "viaTokenName": via_token.as_ref().and_then(|id| token_names.get(id).cloned()),
                "timestamp": ts.to_rfc3339_opts(SecondsFormat::Millis, true),
                "userId": user_id,
                "userName": user_id.as_ref().and_then(|id| names.get(id).cloned()),
                "impersonatorId": impersonator_id,
                "impersonatorName": impersonator_id.as_ref().and_then(|id| names.get(id).cloned()),
                "action": r.get::<String, _>("action"),
                "details": details,
                "references": refs,
            })
        })
        .collect();
    Ok(Json(Value::Array(entries)))
}

async fn filters(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, AUDIT_READ).await?;
    let actions: Vec<String> =
        sqlx::query_scalar(r#"select distinct action from core.audit order by action"#)
            .fetch_all(&auth.db.pool)
            .await?;
    let ids: Vec<String> = sqlx::query_scalar(
        r#"select distinct user_id from core.audit where user_id is not null"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let names = user_names(&auth, ids.into_iter()).await?;
    let mut users: Vec<Value> = names
        .into_iter()
        .map(|(id, name)| json!({ "id": id, "name": name }))
        .collect();
    users.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
    });
    Ok(Json(json!({ "actions": actions, "users": users })))
}

enum Bind {
    Ts(DateTime<Utc>),
    Text(String),
    I64(i64),
}

fn regex_date(value: &str) -> bool {
    value.len() == 10
        && value.as_bytes().get(4) == Some(&b'-')
        && value.as_bytes().get(7) == Some(&b'-')
        && value.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        })
}

async fn user_names(
    auth: &AuthState,
    ids: impl Iterator<Item = String>,
) -> ApiResult<std::collections::HashMap<String, String>> {
    let unique: Vec<Uuid> = ids
        .filter_map(|id| Uuid::parse_str(&id).ok())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    if unique.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows = sqlx::query(r#"select id, display_name from core."user" where id = any($1)"#)
        .bind(&unique)
        .fetch_all(&auth.db.pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.get::<Uuid, _>("id").to_string(),
                r.get::<String, _>("display_name"),
            )
        })
        .collect())
}
