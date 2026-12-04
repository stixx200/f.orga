//! Personal access link write routes (Nest `LinksController` / `LinksService`): create (or replace the key of) the
//! link of a person, show it again, send it by e-mail, revoke it.
//!
//! The link is historized (`personal.access_link`, with `forga_core::history`); the key hash and the encrypted key
//! are hidden fields and never appear in the history. Showing, creating, mailing and revoking write audit entries.
//!
//! Kiosk endpoints live in [`crate::kiosk`].
//!
//! `POST …/link/mail` runs the Nest checks, creates the link if needed and sends the mail through
//! `forga_core::mail` (SMTP settings of the administration; `400 mail.notConfigured` without them, `502 mail.*` if the
//! server refuses).

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, Utc};
use forga_core::access::{grant, Grant};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::crypto::{decrypt_secret, encrypt_secret, server_key};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor, HistoryEntry};
use forga_core::password::{generate_secret, hash_secret};
use serde_json::{json, Value};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

const PERSONAL_MANAGE: &str = "personal.manage";
const ENTITY: &str = "personal.access_link";
const ACCESS_KEY_PREFIX: &str = "fpa_";
/// Hidden fields: never part of the history.
const HIDDEN: &[&str] = &["keyHash", "keyEncrypted"];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route(
            "/api/personal/persons/{person_id}/link",
            post(create).delete(revoke),
        )
        .route("/api/personal/persons/{person_id}/link/show", post(show))
        .route("/api/personal/persons/{person_id}/link/mail", post(mail))
        .with_state(auth)
}

// ----- helpers -----

fn coded(status: StatusCode, code: &str) -> ForgaError {
    ForgaError::new(status, code)
}

fn unknown_person() -> ForgaError {
    coded(StatusCode::NOT_FOUND, "personal.unknownPerson")
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

async fn authorize(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    require_permission(auth, &user, PERSONAL_MANAGE).await?;
    Ok(user)
}

async fn audit(pool: &PgPool, user: &AuthedUser, action: &str, details: Value) -> ApiResult<()> {
    sqlx::query(
        r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
           values ($1, now(), $2, $3, $4, $5)"#,
    )
    .bind(Uuid::now_v7())
    .bind(user.id.to_string())
    .bind(user.impersonator_id())
    .bind(action)
    .bind(details)
    .execute(pool)
    .await?;
    Ok(())
}

/// A new access key: 32 random bytes with the prefix `fpa_`.
fn generate_access_key() -> String {
    format!("{ACCESS_KEY_PREFIX}{}", generate_secret())
}

/// Nest `refuseRestricted(isRestricted(personId))`: processing of the person is restricted (Art. 18).
async fn refuse_restricted(pool: &PgPool, person_id: &str) -> ApiResult<()> {
    if forga_core::privacy::is_restricted(pool, person_id).await? {
        return Err(coded(StatusCode::FORBIDDEN, "privacy.processingRestricted"));
    }
    Ok(())
}

fn secret(auth: &AuthState) -> ApiResult<[u8; 32]> {
    server_key(auth.config.secret_key.as_deref()).ok_or_else(|| coded(StatusCode::SERVICE_UNAVAILABLE, "personal.noSecretKey"))
}

/// Address of f.orga for the link (brigade settings or `FORGA_PUBLIC_URL`).
async fn public_base(auth: &AuthState) -> ApiResult<String> {
    let brigade: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'brigade'")
        .fetch_optional(&auth.db.pool)
        .await?;
    let configured = brigade
        .as_ref()
        .and_then(|b| b.get("publicUrl").and_then(Value::as_str))
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .or_else(|| auth.config.public_url.clone())
        .unwrap_or_default();
    let base = configured.trim_end_matches('/').to_string();
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err(coded(StatusCode::SERVICE_UNAVAILABLE, "personal.noPublicUrl"));
    }
    Ok(base)
}

fn link_url(base: &str, key: &str) -> String {
    format!("{base}/personal#k={key}")
}

// ----- permissions (department tree like Nest `computeGrants(…, subDepartments)`) -----

struct Person {
    id: String,
    first_name: String,
    last_name: String,
    email: String,
    department_ids: Vec<String>,
}

/// Nest `LinksService.may`: in a department of the person; without department: held anywhere.
async fn person(pool: &PgPool, user: &AuthedUser, person_id: &str) -> ApiResult<Person> {
    if person_id.len() != 36 {
        return Err(unknown_person());
    }
    let id = Uuid::parse_str(person_id).map_err(|_| unknown_person())?;
    let row = sqlx::query(
        r#"select p.id::text as id, p.first_name, p.last_name, p.email,
                  coalesce((select array_agg(distinct m.department_id::text) from masterdata.membership m
                            where m.person_id = p.id and m."from" <= current_date
                              and (m."to" is null or m."to" >= current_date)), '{}') as department_ids
           from masterdata.person p where p.id = $1"#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(unknown_person)?;
    let person = Person {
        id: row.get("id"),
        first_name: row.get("first_name"),
        last_name: row.get("last_name"),
        email: row.get("email"),
        department_ids: row.get("department_ids"),
    };
    if !may(pool, user, &person).await? {
        // Nest: `ForbiddenException({ code: 'auth.forbidden' })` without a permission list.
        return Err(coded(StatusCode::FORBIDDEN, "auth.forbidden"));
    }
    Ok(person)
}

async fn may(pool: &PgPool, user: &AuthedUser, person: &Person) -> ApiResult<bool> {
    let Some(grant) = grant(user, PERSONAL_MANAGE) else { return Ok(false) };
    if person.department_ids.is_empty() {
        return Ok(true);
    }
    match grant {
        Grant::Brigade => Ok(true),
        Grant::Departments(ids) => {
            let rows = sqlx::query("select id::text as id, parent_id::text as parent_id from masterdata.department")
                .fetch_all(pool)
                .await?;
            let parents: HashMap<String, Option<String>> =
                rows.into_iter().map(|r| (r.get("id"), r.get("parent_id"))).collect();
            Ok(person.department_ids.iter().any(|d| {
                let mut current = Some(d.clone());
                for _ in 0..64 {
                    let Some(id) = current else { return false };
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

// ----- link -----

struct LinkRow {
    id: Uuid,
    key_prefix: String,
    key_encrypted: Option<String>,
    created_at: DateTime<Utc>,
    last_seen_at: Option<DateTime<Utc>>,
    revoked_at: Option<DateTime<Utc>>,
}

async fn find_link(conn: &mut PgConnection, person_id: &str) -> ApiResult<Option<LinkRow>> {
    Ok(sqlx::query(
        "select id, key_prefix, key_encrypted, created_at, last_seen_at, revoked_at from personal.access_link where person_id = $1",
    )
    .bind(person_id)
    .fetch_optional(conn)
    .await?
    .map(|r| LinkRow {
        id: r.get("id"),
        key_prefix: r.get("key_prefix"),
        key_encrypted: r.get("key_encrypted"),
        created_at: r.get("created_at"),
        last_seen_at: r.get("last_seen_at"),
        revoked_at: r.get("revoked_at"),
    }))
}

fn link_dto(row: &LinkRow, person: &Person) -> Value {
    json!({
        "id": row.id.to_string(),
        "personId": person.id,
        "firstName": person.first_name,
        "lastName": person.last_name,
        "keyPrefix": row.key_prefix,
        "createdAt": iso(row.created_at),
        "lastSeenAt": row.last_seen_at.map(iso),
        "revokedAt": row.revoked_at.map(iso),
        "active": row.revoked_at.is_none(),
    })
}

/// History entry of an update without the hidden fields (`record_updated` reads every column).
async fn record_update(conn: &mut PgConnection, user: &AuthedUser, id: Uuid, before: &history::Fields) -> ApiResult<()> {
    let Some(after) = history::load_fields(conn, ENTITY, id, &[], HIDDEN).await? else { return Ok(()) };
    if let Some(changes) = history::updated_changes(before, &after) {
        history::record_history(
            &mut *conn,
            &HistoryActor::from(user),
            HistoryEntry { entity: ENTITY, entity_id: id.to_string(), parent: None, action: history::UPDATED, changes },
        )
        .await?;
        history::bump_version(conn, ENTITY, id).await?;
    }
    Ok(())
}

/// Creates the link, or replaces the key of the existing one. The clear-text key is returned only here.
async fn create_link(auth: &AuthState, user: &AuthedUser, person_id: &str) -> ApiResult<(Value, String, String)> {
    let pool = &auth.db.pool;
    let person = person(pool, user, person_id).await?;
    refuse_restricted(pool, person_id).await?;
    let secret = secret(auth)?;
    let base = public_base(auth).await?;
    let key = generate_access_key();
    let key_hash = hash_secret(&key);
    let key_prefix: String = key.chars().take(12).collect();
    let key_encrypted = encrypt_secret(&key, &secret);
    let mut tx = pool.begin().await?;
    let id = match find_link(&mut tx, person_id).await? {
        Some(existing) => {
            let before = history::load_fields(&mut tx, ENTITY, existing.id, &[], HIDDEN).await?.unwrap_or_default();
            sqlx::query(
                "update personal.access_link set key_hash = $2, key_prefix = $3, key_encrypted = $4, revoked_at = null, revoked_by = null where id = $1",
            )
            .bind(existing.id)
            .bind(&key_hash)
            .bind(&key_prefix)
            .bind(&key_encrypted)
            .execute(&mut *tx)
            .await?;
            record_update(&mut tx, user, existing.id, &before).await?;
            existing.id
        }
        None => {
            let id = Uuid::now_v7();
            sqlx::query(
                r#"insert into personal.access_link
                   (id, person_id, key_hash, key_prefix, key_encrypted, created_at, created_by, revoked_at, revoked_by, last_seen_at, version)
                   values ($1, $2, $3, $4, $5, now(), $6, null, null, null, 1)"#,
            )
            .bind(id)
            .bind(person_id)
            .bind(&key_hash)
            .bind(&key_prefix)
            .bind(&key_encrypted)
            .bind(&user.display_name)
            .execute(&mut *tx)
            .await?;
            history::record_created_skipping(&mut tx, &HistoryActor::from(user), ENTITY, id, None, &[], HIDDEN).await?;
            id
        }
    };
    let row = find_link(&mut tx, person_id).await?.ok_or_else(unknown_person)?;
    tx.commit().await?;
    audit(pool, user, "personal.link-created", json!({ "personId": person_id, "linkId": id.to_string() })).await?;
    Ok((link_dto(&row, &person), link_url(&base, &key), key))
}

/// `POST /api/personal/persons/{personId}/link` – creates the link or replaces its key.
async fn create(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(person_id): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = authorize(&auth, &jar, &headers).await?;
    let (link, url, key) = create_link(&auth, &user, &person_id).await?;
    Ok((StatusCode::CREATED, Json(json!({ "link": link, "url": url, "key": key }))))
}

/// `POST /api/personal/persons/{personId}/link/show` – shows the link again; every time in the audit log.
async fn show(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(person_id): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = authorize(&auth, &jar, &headers).await?;
    let pool = &auth.db.pool;
    person(pool, &user, &person_id).await?;
    refuse_restricted(pool, &person_id).await?;
    let mut conn = pool.acquire().await?;
    let row = find_link(&mut conn, &person_id)
        .await?
        .filter(|r| r.revoked_at.is_none())
        .ok_or_else(unknown_person)?;
    let secret = secret(&auth)?;
    let key = row
        .key_encrypted
        .as_deref()
        .and_then(|stored| decrypt_secret(stored, &secret))
        .ok_or_else(|| ForgaError::conflict("personal.linkUnavailable"))?;
    audit(pool, &user, "personal.link-shown", json!({ "personId": person_id, "linkId": row.id.to_string() })).await?;
    let url = link_url(&public_base(&auth).await?, &key);
    Ok((StatusCode::CREATED, Json(json!({ "url": url, "key": key }))))
}

/// `DELETE /api/personal/persons/{personId}/link` – revokes the link: the key stops working at once.
async fn revoke(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(person_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers).await?;
    let pool = &auth.db.pool;
    let person = person(pool, &user, &person_id).await?;
    let mut tx = pool.begin().await?;
    let row = find_link(&mut tx, &person_id)
        .await?
        .filter(|r| r.revoked_at.is_none())
        .ok_or_else(unknown_person)?;
    let before = history::load_fields(&mut tx, ENTITY, row.id, &[], HIDDEN).await?.unwrap_or_default();
    sqlx::query(
        "update personal.access_link set key_hash = $2, key_encrypted = null, revoked_at = now(), revoked_by = $3 where id = $1",
    )
    .bind(row.id)
    .bind(hash_secret(&generate_access_key()))
    .bind(&user.display_name)
    .execute(&mut *tx)
    .await?;
    record_update(&mut tx, &user, row.id, &before).await?;
    let updated = find_link(&mut tx, &person_id).await?.ok_or_else(unknown_person)?;
    tx.commit().await?;
    audit(pool, &user, "personal.link-revoked", json!({ "personId": person_id, "linkId": row.id.to_string() })).await?;
    Ok(Json(link_dto(&updated, &person)))
}

/// `POST /api/personal/persons/{personId}/link/mail` – sends the link to the person's e-mail address; without an
/// active link one is created first. The clear-text key is only in the mail. Without SMTP settings `400
/// mail.notConfigured` (after the link was created, like Nest), a failing server gives `502 mail.*`.
async fn mail(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(person_id): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = authorize(&auth, &jar, &headers).await?;
    let pool = &auth.db.pool;
    let person = person(pool, &user, &person_id).await?;
    refuse_restricted(pool, &person_id).await?;
    if person.email.trim().is_empty() {
        return Err(ForgaError::bad_request("personal.noEmail"));
    }
    let base = public_base(&auth).await?;
    let secret = secret(&auth)?;
    let mut conn = pool.acquire().await?;
    let row = find_link(&mut conn, &person_id).await?;
    drop(conn);
    let stored = row
        .as_ref()
        .filter(|r| r.revoked_at.is_none())
        .and_then(|r| r.key_encrypted.as_deref())
        .and_then(|encrypted| decrypt_secret(encrypted, &secret));
    let (key, link_id) = match stored {
        Some(key) => (key, row.as_ref().map(|r| r.id.to_string())),
        None => {
            let (link, _, key) = create_link(&auth, &user, &person_id).await?;
            (key, link.get("id").and_then(Value::as_str).map(str::to_string))
        }
    };
    let mail = link_mail(&person, &link_url(&base, &key));
    forga_core::mail::send_mail(pool, &auth.config, &mail).await?;
    audit(pool, &user, "personal.link-mailed", json!({ "personId": person_id, "linkId": link_id })).await?;
    Ok((StatusCode::CREATED, Json(json!({ "email": person.email }))))
}

/// The e-mail with the link (Nest `LinksService.mail`): German and English, plain text.
fn link_mail(person: &Person, url: &str) -> forga_core::mail::Mail {
    let name = format!("{} {}", person.first_name, person.last_name).trim().to_string();
    let text = [
        format!("Hallo {name},"),
        String::new(),
        "mit diesem Link sehen Sie in f.orga Ihre eigenen Daten. Er gilt nur für Sie:".to_string(),
        url.to_string(),
        String::new(),
        "Wenn Sie den Link nicht erwartet haben, ignorieren Sie diese E-Mail.".to_string(),
        String::new(),
        format!("Hello {name},"),
        String::new(),
        "this link shows your own data in f.orga. It is meant only for you:".to_string(),
        url.to_string(),
        String::new(),
        "If you did not expect this link, ignore this e-mail.".to_string(),
    ]
    .join("\n");
    forga_core::mail::Mail::text(person.email.clone(), "f.orga: Persönlicher Zugang / Personal access", text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_keys_have_the_prefix_and_32_random_bytes() {
        let key = generate_access_key();
        assert!(key.starts_with("fpa_"));
        assert_eq!(key.len(), 4 + 43);
        assert_ne!(key, generate_access_key());
    }

    #[test]
    fn link_mail_names_the_person_and_carries_the_url_twice() {
        let person = Person {
            id: "1".into(),
            first_name: "Erika".into(),
            last_name: "Muster".into(),
            email: "erika@example.org".into(),
            department_ids: vec![],
        };
        let mail = link_mail(&person, "https://f.example/personal#k=fpa_x");
        assert_eq!(mail.to, "erika@example.org");
        assert!(mail.text.starts_with("Hallo Erika Muster,"));
        assert!(mail.text.contains("Hello Erika Muster,"));
        assert_eq!(mail.text.matches("https://f.example/personal#k=fpa_x").count(), 2);
    }

    #[test]
    fn link_url_points_to_the_personal_page() {
        assert_eq!(link_url("https://f.example", "fpa_x"), "https://f.example/personal#k=fpa_x");
    }
}
