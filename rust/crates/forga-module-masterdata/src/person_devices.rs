//! Person device tokens for the info terminal (Nest `PersonDevicesController`).

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, Utc};
use forga_core::auth::AuthState;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{
    load_fields, record_created_skipping, record_history, updated_changes, HistoryActor, HistoryEntry,
    HistoryParent, UPDATED,
};
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::common::{audit, conflict, not_found, table_exists, Scope, PERSONS_READ, PERSONS_WRITE};
use crate::driver_licenses::{normalize_rfid, token_hash};
use crate::form::open;
use crate::persons_write::load_person;

const DEVICE_TABLE: &str = "masterdata.person_device_token";
const PERSON_TABLE: &str = "masterdata.person";
const DEVICE_RENAMES: &[(&str, &str)] = &[("personId", "person")];
const DEVICE_HIDDEN: &[&str] = &["codeHash"];

fn person_parent(person: Uuid) -> HistoryParent {
    HistoryParent::new(PERSON_TABLE, person)
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route(
            "/api/masterdata/persons/{id}/device-tokens",
            get(list).post(register),
        )
        .route(
            "/api/masterdata/persons/{id}/device-tokens/{token_id}/revoke",
            post(revoke),
        )
        .with_state(auth)
}

fn iso(at: Option<DateTime<Utc>>) -> Value {
    match at {
        Some(t) => json!(t.to_rfc3339_opts(SecondsFormat::Millis, true)),
        None => Value::Null,
    }
}

fn token_json(r: &sqlx::postgres::PgRow) -> Value {
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "kind": r.get::<String, _>("kind"),
        "suffix": r.get::<String, _>("suffix"),
        "registeredAt": iso(Some(r.get("registered_at"))),
        "registeredBy": r.get::<String, _>("registered_by"),
        "revokedAt": iso(r.get("revoked_at")),
        "revokedBy": r.get::<Option<String>, _>("revoked_by"),
        "revokeReason": r.get::<Option<String>, _>("revoke_reason"),
    })
}

async fn list_tokens(conn: &mut PgConnection, person_id: Uuid) -> ApiResult<Vec<Value>> {
    let rows = sqlx::query(
        r#"select id, kind, suffix, registered_at, registered_by, revoked_at, revoked_by, revoke_reason
           from masterdata.person_device_token
           where person_id = $1
           order by registered_at desc"#,
    )
    .bind(person_id)
    .fetch_all(conn)
    .await?;
    Ok(rows.iter().map(token_json).collect())
}

async fn assert_free(auth: &AuthState, person_id: Uuid, code: &str) -> ApiResult<(String, bool)> {
    if normalize_rfid(code).is_empty() {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    let Some(code_hash) = token_hash(code, auth.config.secret_key.as_deref()) else {
        return Err(ForgaError::new(StatusCode::SERVICE_UNAVAILABLE, "masterdata.noSecretKey"));
    };
    let device: Option<Uuid> = sqlx::query_scalar(
        r#"select person_id from masterdata.person_device_token where code_hash = $1 and revoked_at is null"#,
    )
    .bind(&code_hash)
    .fetch_optional(&auth.db.pool)
    .await?;
    if device.is_some_and(|p| p != person_id) {
        return Err(conflict("masterdata.tokenTaken", json!({})));
    }
    if table_exists(&auth.db.pool, "masterdata.driver_license_token").await {
        let licence: Option<Uuid> = sqlx::query_scalar(
            r#"select person_id from masterdata.driver_license_token where code_hash = $1 and revoked_at is null"#,
        )
        .bind(&code_hash)
        .fetch_optional(&auth.db.pool)
        .await?;
        if licence.is_some_and(|p| p != person_id) {
            return Err(conflict("masterdata.tokenTaken", json!({})));
        }
    }
    Ok((code_hash, device.is_some()))
}

/// `GET /api/masterdata/persons/:id/device-tokens`
async fn list(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PERSONS_READ).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let _ = load_person(&auth, &scope, &user, &mut conn, id, PERSONS_READ).await?;
    Ok(Json(Value::Array(list_tokens(&mut conn, id).await?)))
}

/// `POST /api/masterdata/persons/:id/device-tokens`
async fn register(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let kind = f.choice("kind", &["nfc", "barcode"], None);
    let code = f.string("code", None, true);
    f.done()?;
    if code.trim().chars().count() < 4 || code.trim().chars().count() > 200 {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let _ = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    let (code_hash, taken) = assert_free(&auth, id, code.trim()).await?;
    if !taken {
        let actor = HistoryActor::from(&user);
        let previous: Vec<Uuid> = sqlx::query_scalar(
            r#"select id from masterdata.person_device_token where person_id = $1 and revoked_at is null"#,
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        for token_id in &previous {
            let before = load_fields(&mut tx, DEVICE_TABLE, *token_id, DEVICE_RENAMES, DEVICE_HIDDEN)
                .await?
                .unwrap_or_default();
            sqlx::query(
                r#"update masterdata.person_device_token
                   set revoked_at = now(), revoked_by = $2, revoke_reason = 'replaced'
                   where id = $1"#,
            )
            .bind(token_id)
            .bind(&user.display_name)
            .execute(&mut *tx)
            .await?;
            let after = load_fields(&mut tx, DEVICE_TABLE, *token_id, DEVICE_RENAMES, DEVICE_HIDDEN)
                .await?
                .unwrap_or_default();
            if let Some(changes) = updated_changes(&before, &after) {
                record_history(
                    &mut tx,
                    &actor,
                    HistoryEntry {
                        entity: DEVICE_TABLE,
                        entity_id: token_id.to_string(),
                        parent: Some(person_parent(id)),
                        action: UPDATED,
                        changes,
                    },
                )
                .await?;
            }
        }
        let normalized = normalize_rfid(code.trim());
        let suffix: String = normalized.chars().rev().take(4).collect::<String>().chars().rev().collect();
        let token_id = Uuid::now_v7();
        sqlx::query(
            r#"insert into masterdata.person_device_token
               (id, person_id, kind, code_hash, suffix, registered_at, registered_by,
                revoked_at, revoked_by, revoke_reason)
               values ($1, $2, $3, $4, $5, now(), $6, null, null, null)"#,
        )
        .bind(token_id)
        .bind(id)
        .bind(&kind)
        .bind(&code_hash)
        .bind(&suffix)
        .bind(&user.display_name)
        .execute(&mut *tx)
        .await?;
        record_created_skipping(
            &mut tx,
            &actor,
            DEVICE_TABLE,
            token_id,
            Some(person_parent(id)),
            DEVICE_RENAMES,
            DEVICE_HIDDEN,
        )
        .await?;
        tx.commit().await?;
        audit(
            &auth.db.pool,
            &user,
            "masterdata.person-token-registered",
            json!({
                "personId": id.to_string(),
                "tokenId": token_id.to_string(),
                "kind": kind,
                "suffix": suffix,
                "replaced": previous.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
            }),
        )
        .await?;
    } else {
        tx.commit().await?;
    }
    let mut conn = auth.db.pool.acquire().await?;
    Ok(Json(Value::Array(list_tokens(&mut conn, id).await?)))
}

/// `POST /api/masterdata/persons/:id/device-tokens/:tokenId/revoke`
async fn revoke(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, token_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let reason = f.string("reason", None, true);
    f.done()?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut tx = auth.db.pool.begin().await?;
    let _ = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    let token = sqlx::query(
        r#"select id, suffix, revoked_at from masterdata.person_device_token
           where id = $1 and person_id = $2"#,
    )
    .bind(token_id)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(not_found)?;
    let already: Option<DateTime<Utc>> = token.get("revoked_at");
    if already.is_none() {
        let suffix: String = token.get("suffix");
        let actor = HistoryActor::from(&user);
        let before = load_fields(&mut tx, DEVICE_TABLE, token_id, DEVICE_RENAMES, DEVICE_HIDDEN)
            .await?
            .unwrap_or_default();
        sqlx::query(
            r#"update masterdata.person_device_token
               set revoked_at = now(), revoked_by = $2, revoke_reason = $3
               where id = $1"#,
        )
        .bind(token_id)
        .bind(&user.display_name)
        .bind(&reason)
        .execute(&mut *tx)
        .await?;
        let after = load_fields(&mut tx, DEVICE_TABLE, token_id, DEVICE_RENAMES, DEVICE_HIDDEN)
            .await?
            .unwrap_or_default();
        if let Some(changes) = updated_changes(&before, &after) {
            record_history(
                &mut tx,
                &actor,
                HistoryEntry {
                    entity: DEVICE_TABLE,
                    entity_id: token_id.to_string(),
                    parent: Some(person_parent(id)),
                    action: UPDATED,
                    changes,
                },
            )
            .await?;
        }
        tx.commit().await?;
        audit(
            &auth.db.pool,
            &user,
            "masterdata.person-token-revoked",
            json!({
                "personId": id.to_string(),
                "tokenId": token_id.to_string(),
                "suffix": suffix,
                "reason": reason,
            }),
        )
        .await?;
    } else {
        tx.commit().await?;
    }
    let mut conn = auth.db.pool.acquire().await?;
    Ok(Json(Value::Array(list_tokens(&mut conn, id).await?)))
}
