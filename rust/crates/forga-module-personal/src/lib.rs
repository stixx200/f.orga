//! Personal HTTP routes (access-link list reads; link writes in `write`; kiosk in `kiosk`).

mod kiosk;
mod write;

/// Nest personal history permissions.
pub fn register_history() {
    forga_core::history_api::register_permission("personal.access_link", "personal.read");
}

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Utc};
use forga_core::access::{grant, Grant};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_permission, require_user};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

const PERSONAL_READ: &str = "personal.read";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/personal/links", get(links))
        .route("/api/personal/persons/{person_id}/link", get(person_link))
        .with_state(auth.clone())
        .merge(write::routes(auth.clone()))
        .merge(kiosk::routes(auth))
}

fn coded(status: StatusCode, code: &str) -> ForgaError {
    ForgaError::new(status, code)
}

fn iso(ts: Option<DateTime<Utc>>) -> Value {
    match ts {
        Some(t) => json!(t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        None => Value::Null,
    }
}

fn to_dto(r: &sqlx::postgres::PgRow) -> Value {
    let revoked: Option<DateTime<Utc>> = r.get("revoked_at");
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "personId": r.get::<String, _>("person_id"),
        "firstName": r.get::<String, _>("first_name"),
        "lastName": r.get::<String, _>("last_name"),
        "keyPrefix": r.get::<String, _>("key_prefix"),
        "createdAt": iso(Some(r.get("created_at"))),
        "lastSeenAt": iso(r.get("last_seen_at")),
        "revokedAt": iso(revoked),
        "active": revoked.is_none(),
    })
}

/// Nest `LinksService.may`: permission in a current department of the person (parent grants included);
/// without department: held anywhere.
async fn may_read(pool: &PgPool, user: &AuthedUser, department_ids: &[String]) -> ApiResult<bool> {
    let Some(g) = grant(user, PERSONAL_READ) else {
        return Ok(false);
    };
    if department_ids.is_empty() {
        return Ok(true);
    }
    match g {
        Grant::Brigade => Ok(true),
        Grant::Departments(ids) => {
            let rows = sqlx::query("select id::text as id, parent_id::text as parent_id from masterdata.department")
                .fetch_all(pool)
                .await?;
            let parents: HashMap<String, Option<String>> =
                rows.into_iter().map(|r| (r.get("id"), r.get("parent_id"))).collect();
            Ok(department_ids.iter().any(|d| {
                let mut current = Some(d.clone());
                for _ in 0..64 {
                    let Some(id) = current else {
                        return false;
                    };
                    if ids.contains(&id) {
                        return true;
                    }
                    current = parents.get(&id).cloned().flatten();
                }
                false
            }))
        }
    }
}

async fn department_ids(pool: &PgPool, person_id: &str) -> ApiResult<Vec<String>> {
    let id = Uuid::parse_str(person_id).map_err(|_| coded(StatusCode::NOT_FOUND, "personal.unknownPerson"))?;
    Ok(sqlx::query_scalar(
        r#"select coalesce((select array_agg(distinct m.department_id::text) from masterdata.membership m
                            where m.person_id = $1 and m."from" <= current_date
                              and (m."to" is null or m."to" >= current_date)), '{}')"#,
    )
    .bind(id)
    .fetch_one(pool)
    .await?)
}

/// `GET /api/personal/links` — Nest `@RequirePermissions(PERSONAL_READ)` + department scope.
async fn links(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PERSONAL_READ).await?;
    let rows = sqlx::query(
        r#"select l.id, l.person_id, l.key_prefix, l.created_at, l.last_seen_at, l.revoked_at,
                  p.first_name, p.last_name,
                  coalesce((select array_agg(distinct m.department_id::text) from masterdata.membership m
                            where m.person_id = p.id and m."from" <= current_date
                              and (m."to" is null or m."to" >= current_date)), '{}') as department_ids
           from personal.access_link l
           join masterdata.person p on p.id::text = l.person_id
           order by l.created_at desc"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let mut out = Vec::new();
    for r in &rows {
        let depts: Vec<String> = r.get("department_ids");
        if may_read(&auth.db.pool, &user, &depts).await? {
            out.push(to_dto(r));
        }
    }
    Ok(Json(json!(out)))
}

/// `GET /api/personal/persons/:personId/link` — Nest `current` with PERSONAL_READ.
async fn person_link(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(person_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PERSONAL_READ).await?;
    if person_id.len() != 36 || Uuid::parse_str(&person_id).is_err() {
        return Err(coded(StatusCode::NOT_FOUND, "personal.unknownPerson"));
    }
    let exists: bool = sqlx::query_scalar("select exists(select 1 from masterdata.person where id::text = $1)")
        .bind(&person_id)
        .fetch_one(&auth.db.pool)
        .await?;
    if !exists {
        return Err(coded(StatusCode::NOT_FOUND, "personal.unknownPerson"));
    }
    let depts = department_ids(&auth.db.pool, &person_id).await?;
    if !may_read(&auth.db.pool, &user, &depts).await? {
        return Err(coded(StatusCode::FORBIDDEN, "auth.forbidden"));
    }
    let row = sqlx::query(
        r#"select l.id, l.person_id, l.key_prefix, l.created_at, l.last_seen_at, l.revoked_at,
                  p.first_name, p.last_name
           from personal.access_link l
           join masterdata.person p on p.id::text = l.person_id
           where l.person_id = $1"#,
    )
    .bind(&person_id)
    .fetch_optional(&auth.db.pool)
    .await?;
    match row {
        Some(r) => Ok(Json(to_dto(&r))),
        None => Ok(Json(Value::Null)),
    }
}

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
