//! Attachments HTTP API + access registry (Nest `attachments/attachments.ts`).
//!
//! Modules register per-owner-type access via [`register`]. Without a registration, access is denied.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::auth::{AuthState, AuthedUser};
use crate::error::{ApiResult, ForgaError};
use crate::guard::{require_csrf_for, require_user};

const ATTACHMENT_MAX_SIZE: usize = 10 * 1024 * 1024;
const ATTACHMENT_MAX_PER_RECORD: i64 = 50;
const ATTACHMENT_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/webp",
    "application/pdf",
];

type CheckFuture = Pin<Box<dyn Future<Output = bool> + Send>>;
type CheckFn = Arc<dyn Fn(AuthState, AuthedUser, String) -> CheckFuture + Send + Sync>;
type LocateFuture = Pin<Box<dyn Future<Output = String> + Send>>;
type LocateFn = Arc<dyn Fn(AuthState, String) -> LocateFuture + Send + Sync>;

#[derive(Clone)]
struct Access {
    read: CheckFn,
    write: CheckFn,
    max: Option<i64>,
    images_only: bool,
    locate: Option<LocateFn>,
}

fn registry() -> &'static RwLock<HashMap<String, Access>> {
    static REG: OnceLock<RwLock<HashMap<String, Access>>> = OnceLock::new();
    REG.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Nest `Attachments.register` without shared storage (`locate`).
pub fn register(
    owner_type: &str,
    read: impl Fn(AuthState, AuthedUser, String) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync + 'static,
    write: impl Fn(AuthState, AuthedUser, String) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync + 'static,
    max: Option<i64>,
    images_only: bool,
) {
    insert_access(owner_type, Arc::new(read), Arc::new(write), max, images_only, None);
}

/// Nest `Attachments.register` with `locate` (several records share one storage id).
pub fn register_with_locate(
    owner_type: &str,
    read: impl Fn(AuthState, AuthedUser, String) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync + 'static,
    write: impl Fn(AuthState, AuthedUser, String) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync + 'static,
    max: Option<i64>,
    images_only: bool,
    locate: impl Fn(AuthState, String) -> Pin<Box<dyn Future<Output = String> + Send>> + Send + Sync + 'static,
) {
    insert_access(
        owner_type,
        Arc::new(read),
        Arc::new(write),
        max,
        images_only,
        Some(Arc::new(locate)),
    );
}

fn insert_access(
    owner_type: &str,
    read: CheckFn,
    write: CheckFn,
    max: Option<i64>,
    images_only: bool,
    locate: Option<LocateFn>,
) {
    if let Ok(mut map) = registry().write() {
        map.insert(
            owner_type.to_string(),
            Access {
                read,
                write,
                max,
                images_only,
                locate,
            },
        );
    }
}

/// Convenience: both read and write require holding `permission` (any effective grant).
pub fn register_permission(owner_type: &str, permission: &'static str) {
    register(
        owner_type,
        move |_auth, user, _id| Box::pin(async move { AuthState::can(&user, permission) }),
        move |_auth, user, _id| Box::pin(async move { AuthState::can(&user, permission) }),
        None,
        false,
    );
}

fn matches_type(data: &[u8], content_type: &str) -> bool {
    match content_type {
        "image/png" => data.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
        "image/jpeg" => data.len() >= 3 && data[0] == 0xff && data[1] == 0xd8 && data[2] == 0xff,
        "image/webp" => data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP",
        "application/pdf" => data.starts_with(b"%PDF-"),
        _ => false,
    }
}

fn to_dto(row: &sqlx::postgres::PgRow) -> Value {
    let created_at: DateTime<Utc> = row.get("created_at");
    json!({
        "id": row.get::<Uuid, _>("id").to_string(),
        "ownerType": row.get::<String, _>("owner_type"),
        "ownerId": row.get::<String, _>("owner_id"),
        "fileName": row.get::<String, _>("file_name"),
        "contentType": row.get::<String, _>("content_type"),
        "size": row.get::<i32, _>("size"),
        "createdBy": row.get::<String, _>("created_by"),
        "createdAt": created_at.to_rfc3339_opts(SecondsFormat::Millis, true),
        "source": parse_source(row.try_get::<Option<String>, _>("source").ok().flatten()),
    })
}

/// JSON of an `AttachmentSource` (photos found on the internet), `null` when absent or unreadable.
fn parse_source(raw: Option<String>) -> Value {
    raw.and_then(|text| serde_json::from_str::<Value>(&text).ok()).unwrap_or(Value::Null)
}

/// The image type of the content (magic bytes), or `None` (Nest `sniffImageType`).
pub fn sniff_image_type(data: &[u8]) -> Option<&'static str> {
    ["image/png", "image/jpeg", "image/webp"]
        .into_iter()
        .find(|t| matches_type(data, t))
}


async fn allowed(
    auth: &AuthState,
    user: &AuthedUser,
    owner_type: &str,
    owner_id: &str,
    mode: &str,
) -> ApiResult<bool> {
    let access = {
        let map = registry()
            .read()
            .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?;
        map.get(owner_type).cloned()
    };
    let Some(access) = access else {
        return Ok(false);
    };
    let check = if mode == "write" { &access.write } else { &access.read };
    Ok(check(auth.clone(), user.clone(), owner_id.to_string()).await)
}

pub async fn locate(auth: &AuthState, owner_type: &str, owner_id: &str) -> String {
    let locate = {
        let map = registry().read().ok();
        map.and_then(|m| m.get(owner_type).and_then(|a| a.locate.clone()))
    };
    match locate {
        Some(f) => f(auth.clone(), owner_id.to_string()).await,
        None => owner_id.to_string(),
    }
}

pub async fn require_access(
    auth: &AuthState,
    user: &AuthedUser,
    owner_type: &str,
    owner_id: &str,
    mode: &str,
) -> ApiResult<()> {
    if owner_type.is_empty() || owner_id.is_empty() {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    if !allowed(auth, user, owner_type, owner_id, "read").await? {
        return Err(ForgaError::not_found());
    }
    if mode == "write" && !allowed(auth, user, owner_type, owner_id, "write").await? {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden"));
    }
    Ok(())
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route(
            "/api/core/attachments",
            // axum reads at most 2 MiB by default; the file limit (10 MiB) is checked in the handler.
            get(list).post(upload).layer(DefaultBodyLimit::max(ATTACHMENT_MAX_SIZE + 1024 * 1024)),
        )
        .route("/api/core/attachments/photos", get(photos))
        .route("/api/core/attachments/{id}/file", get(file))
        .route("/api/core/attachments/{id}", delete(remove))
        .with_state(auth)
}

#[derive(Debug, Deserialize)]
struct OwnerQuery {
    #[serde(rename = "type")]
    owner_type: Option<String>,
    id: Option<String>,
}

async fn list(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<OwnerQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let owner_type = query.owner_type.unwrap_or_default();
    let owner_id = query.id.unwrap_or_default();
    require_access(&auth, &user, &owner_type, &owner_id, "read").await?;
    let stored_id = locate(&auth, &owner_type, &owner_id).await;
    let rows = sqlx::query(
        r#"select id, owner_type, owner_id, file_name, content_type, size, created_by, created_at, source
           from core.attachment where owner_type = $1 and owner_id = $2 order by created_at asc"#,
    )
    .bind(&owner_type)
    .bind(&stored_id)
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(Json(Value::Array(rows.iter().map(to_dto).collect())))
}

async fn upload(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<OwnerQuery>,
    mut multipart: Multipart,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    let owner_type = query.owner_type.unwrap_or_default();
    let owner_id = query.id.unwrap_or_default();
    require_access(&auth, &user, &owner_type, &owner_id, "write").await?;

    let mut file_name: Option<String> = None;
    let mut content_type: Option<String> = None;
    let mut data: Option<Vec<u8>> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|_| ForgaError::bad_request("imports.fileMissing"))?
    {
        if field.name() != Some("file") {
            continue;
        }
        file_name = field.file_name().map(|s| s.to_string());
        content_type = field.content_type().map(|s| s.to_string());
        data = Some(
            field
                .bytes()
                .await
                .map_err(|_| ForgaError::bad_request("imports.fileMissing"))?
                .to_vec(),
        );
    }
    let (Some(name), Some(mime), Some(bytes)) = (file_name, content_type, data) else {
        return Err(ForgaError::bad_request("imports.fileMissing"));
    };
    if bytes.len() > ATTACHMENT_MAX_SIZE {
        return Err(ForgaError::bad_request("attachments.type"));
    }
    // Nest: Latin-1 → UTF-8 for browser names (`Buffer.from(…, 'latin1').toString('utf8')`); keep basename.
    let file_name = {
        let restored = restore_browser_filename(&name);
        restored
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("datei")
            .chars()
            .take(200)
            .collect::<String>()
    };
    let file_name = if file_name.is_empty() {
        "datei".into()
    } else {
        file_name
    };
    let stored = store(
        &auth,
        &user,
        &owner_type,
        &owner_id,
        NewFile {
            file_name,
            content_type: mime,
            data: bytes,
            source: None,
        },
    )
    .await?;
    Ok((StatusCode::CREATED, Json(stored)))
}

/// A file to store for a record (Nest `Attachments.store` input).
pub struct NewFile {
    pub file_name: String,
    pub content_type: String,
    pub data: Vec<u8>,
    /// JSON of an `AttachmentSource` for photos found on the internet.
    pub source: Option<Value>,
}

/// Stores a file for a record (the caller checked the write permission): honours `max` (`1` replaces the old
/// file) and `imagesOnly`, removes metadata of photos and writes the audit entry (Nest `Attachments.store`).
pub async fn store(
    auth: &AuthState,
    user: &AuthedUser,
    owner_type: &str,
    requested_owner_id: &str,
    file: NewFile,
) -> ApiResult<Value> {
    let owner_id = locate(auth, owner_type, requested_owner_id).await;
    let (max, images_only) = {
        let map = registry()
            .read()
            .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?;
        let access = map.get(owner_type);
        (
            access.and_then(|a| a.max).unwrap_or(ATTACHMENT_MAX_PER_RECORD),
            access.map(|a| a.images_only).unwrap_or(false),
        )
    };
    if !ATTACHMENT_TYPES.contains(&file.content_type.as_str()) || !matches_type(&file.data, &file.content_type) {
        return Err(ForgaError::bad_request("attachments.type"));
    }
    if images_only && !file.content_type.starts_with("image/") {
        return Err(ForgaError::bad_request("attachments.type"));
    }
    let original_len = file.data.len();
    let stored = crate::image_metadata::strip_image_metadata(file.data, &file.content_type);
    let metadata_removed = stored.len() != original_len;
    let id = Uuid::now_v7();
    let source_text = file.source.as_ref().map(|v| v.to_string());

    // Nest `Attachments.store`: remove-old + create in one flush. Without a TX, max=1 replace
    // can delete the sole photo/PDF and leave the owner empty if insert fails.
    let mut tx = auth.db.pool.begin().await?;
    let existing: i64 = sqlx::query_scalar(
        r#"select count(*) from core.attachment where owner_type = $1 and owner_id = $2"#,
    )
    .bind(owner_type)
    .bind(&owner_id)
    .fetch_one(&mut *tx)
    .await?;
    if max == 1 && existing > 0 {
        sqlx::query(r#"delete from core.attachment where owner_type = $1 and owner_id = $2"#)
            .bind(owner_type)
            .bind(&owner_id)
            .execute(&mut *tx)
            .await?;
    } else if existing >= max {
        tx.rollback().await?;
        return Err(ForgaError::bad_request("attachments.tooMany").with_params(json!({ "max": max })));
    }
    sqlx::query(
        r#"insert into core.attachment
           (id, owner_type, owner_id, file_name, content_type, size, data, created_by, created_at, source)
           values ($1, $2, $3, $4, $5, $6, $7, $8, now(), $9)"#,
    )
    .bind(id)
    .bind(owner_type)
    .bind(&owner_id)
    .bind(&file.file_name)
    .bind(&file.content_type)
    .bind(stored.len() as i32)
    .bind(&stored)
    .bind(&user.display_name)
    .bind(&source_text)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut details = json!({
        "ownerType": owner_type,
        "ownerId": owner_id,
        "fileName": file.file_name,
        "size": stored.len(),
        "metadataRemoved": metadata_removed,
    });
    if let Some(provider) = file.source.as_ref().and_then(|s| s.get("providerId")).cloned() {
        details["source"] = provider;
    }
    auth.audit("attachments.added", details, Some(user.id), user.impersonator.as_ref().map(|i| i.id))
        .await?;

    let row = sqlx::query(
        r#"select id, owner_type, owner_id, file_name, content_type, size, created_by, created_at, source
           from core.attachment where id = $1"#,
    )
    .bind(id)
    .fetch_one(&auth.db.pool)
    .await?;
    Ok(to_dto(&row))
}

#[derive(Debug, Deserialize)]
struct PhotosQuery {
    #[serde(rename = "type")]
    owner_type: Option<String>,
}

/// The first photo of every record of one owner type, for thumbnails in tables (Nest `GET photos`).
async fn photos(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<PhotosQuery>,
) -> ApiResult<Json<Value>> {
    require_user(&auth, &jar, &headers).await?;
    let owner_type = query.owner_type.unwrap_or_default();
    if owner_type.is_empty() {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    let first = first_images(&auth, &owner_type).await?;
    Ok(Json(Value::Array(
        first
            .into_iter()
            .map(|(owner_id, id)| json!({ "ownerId": owner_id, "id": id }))
            .collect(),
    )))
}

/// The first image of every record of an owner type, by the id the files are stored under, in the order the
/// records were first photographed (Nest `Attachments.firstImages`: oldest attachment first).
pub async fn first_images(auth: &AuthState, owner_type: &str) -> ApiResult<Vec<(String, String)>> {
    let rows = sqlx::query(
        r#"select id, owner_id from core.attachment
           where owner_type = $1 and content_type like 'image/%' order by created_at asc"#,
    )
    .bind(owner_type)
    .fetch_all(&auth.db.pool)
    .await?;
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for row in rows {
        let owner_id: String = row.get("owner_id");
        if seen.insert(owner_id.clone()) {
            out.push((owner_id, row.get::<Uuid, _>("id").to_string()));
        }
    }
    Ok(out)
}

/// Nest multer quirk: browsers send UTF-8 filenames that Node stores as Latin-1 mojibake.
/// Reinterpret Latin-1 code units as UTF-8 when that yields a different valid string; leave
/// already-correct Unicode alone (single high bytes are not valid UTF-8 sequences).
fn restore_browser_filename(name: &str) -> String {
    if name.chars().any(|c| (c as u32) > 0xff) {
        return name.to_string();
    }
    let bytes: Vec<u8> = name.chars().map(|c| c as u8).collect();
    match String::from_utf8(bytes) {
        Ok(decoded) if decoded != name => decoded,
        _ => name.to_string(),
    }
}

async fn file(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    let id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let row = sqlx::query(
        r#"select owner_type, owner_id, file_name, content_type, data from core.attachment where id = $1"#,
    )
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(ForgaError::not_found)?;
    let owner_type: String = row.get("owner_type");
    let owner_id: String = row.get("owner_id");
    require_access(&auth, &user, &owner_type, &owner_id, "read").await?;
    let file_name: String = row.get("file_name");
    let content_type: String = row.get("content_type");
    let data: Vec<u8> = row.get("data");
    let mut response = Response::new(axum::body::Body::from(data));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&content_type).unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    if let Ok(v) = HeaderValue::from_str(&format!(
        "inline; filename*=UTF-8''{}",
        urlencoding_simple(&file_name)
    )) {
        headers.insert(header::CONTENT_DISPOSITION, v);
    }
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; img-src 'self'; style-src 'unsafe-inline'; sandbox"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=300"));
    Ok(response)
}

async fn remove(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    let id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let row = sqlx::query(
        r#"select owner_type, owner_id, file_name from core.attachment where id = $1"#,
    )
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(ForgaError::not_found)?;
    let owner_type: String = row.get("owner_type");
    let owner_id: String = row.get("owner_id");
    let file_name: String = row.get("file_name");
    require_access(&auth, &user, &owner_type, &owner_id, "write").await?;
    sqlx::query("delete from core.attachment where id = $1")
        .bind(id)
        .execute(&auth.db.pool)
        .await?;
    auth.audit(
        "attachments.removed",
        json!({ "ownerType": owner_type, "ownerId": owner_id, "fileName": file_name }),
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn urlencoding_simple(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_image_type_by_magic_bytes() {
        assert_eq!(sniff_image_type(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0]), Some("image/png"));
        assert_eq!(sniff_image_type(&[0xff, 0xd8, 0xff, 0xe0]), Some("image/jpeg"));
        assert_eq!(sniff_image_type(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_image_type(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"), None);
        assert_eq!(sniff_image_type(b"GIF89a"), None);
    }
}
