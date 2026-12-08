//! Photos by address and image search on the internet (Nest `attachments/image-search.ts`):
//! `GET capabilities`, `POST from-url`, `GET image-search`, `POST image-search/apply`, `POST image-search/auto`.
//!
//! Providers are Openverse and Wikimedia Commons. The server loads the thumbnails (the browser never loads
//! third-party images) and every address goes through [`safe_fetch`] (private networks refused).

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::attachments::{require_access, sniff_image_type, store, NewFile};
use crate::auth::AuthState;
use crate::error::{validation_failed, ApiResult, ForgaError};
use crate::guard::{require_csrf_for, require_user};
use crate::import_url_fetch::{safe_fetch, SafeFetchOptions, UrlImportError};

const ATTACHMENT_MAX_SIZE: usize = 10 * 1024 * 1024;
const IMAGE_USER_AGENT: &str = "f.orga image search (+https://github.com/stixx200/f.orga)";
const RESULTS: usize = 8;
const MIN_WIDTH: i64 = 400;
const THUMBNAIL_MAX_BYTES: usize = 300 * 1024;

/// `FORGA_IMAGE_SEARCH=false` switches the search on the internet and the automatic mode off.
pub fn image_search_enabled() -> bool {
    std::env::var("FORGA_IMAGE_SEARCH").map(|v| v != "false").unwrap_or(true)
}

/// `FORGA_IMPORT_URL_ALLOW_PRIVATE=true` (tests, closed networks): private addresses and plain http are allowed.
fn allow_private() -> bool {
    std::env::var("FORGA_IMPORT_URL_ALLOW_PRIVATE").map(|v| v == "true").unwrap_or(false)
}

/// A search result of a provider before the thumbnail is loaded.
#[derive(Debug, Clone, PartialEq)]
pub struct RawImage {
    pub provider_id: &'static str,
    pub title: Option<String>,
    pub creator: Option<String>,
    pub license: Option<String>,
    pub license_url: Option<String>,
    pub source_url: Option<String>,
    pub image_url: String,
    pub thumbnail_url: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

impl RawImage {
    /// The `AttachmentSource` part of the result.
    fn source(&self) -> Value {
        json!({
            "providerId": self.provider_id,
            "title": self.title,
            "creator": self.creator,
            "license": self.license,
            "licenseUrl": self.license_url,
            "sourceUrl": self.source_url,
        })
    }
}

fn str_of(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn num_of(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_f64).filter(|n| n.is_finite()).map(|n| n as i64)
}

/// Parses the answer of the Openverse API (`/v1/images/`).
pub fn parse_openverse(json: &Value) -> Vec<RawImage> {
    let Some(results) = json.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut images = Vec::new();
    for entry in results {
        let Some(image_url) = str_of(entry.get("url")) else {
            continue;
        };
        let code = str_of(entry.get("license"));
        let version = str_of(entry.get("license_version"));
        let license = code.map(|code| {
            let name = match code.as_str() {
                "cc0" => "CC0".to_string(),
                "pdm" => "PDM".to_string(),
                other => format!("CC {}", other.to_uppercase()),
            };
            match version {
                Some(v) => format!("{name} {v}"),
                None => name,
            }
        });
        images.push(RawImage {
            provider_id: "openverse",
            title: str_of(entry.get("title")),
            creator: str_of(entry.get("creator")),
            license,
            license_url: str_of(entry.get("license_url")),
            source_url: str_of(entry.get("foreign_landing_url")),
            image_url,
            thumbnail_url: str_of(entry.get("thumbnail")),
            width: num_of(entry.get("width")),
            height: num_of(entry.get("height")),
        });
    }
    images
}

/// Removes HTML tags and entities of a Commons metadata value (Nest `plainText`).
pub fn plain_text(html: Option<&str>) -> Option<String> {
    let html = html?;
    let mut without_tags = String::new();
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => without_tags.push(c),
            _ => {}
        }
    }
    let text = without_tags
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#039;", "'")
        .replace("&#39;", "'");
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

/// Parses the answer of the Wikimedia Commons API (`generator=search`, `prop=imageinfo`).
pub fn parse_commons(json: &Value) -> Vec<RawImage> {
    let Some(pages) = json.pointer("/query/pages").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut entries: Vec<&Value> = pages.values().collect();
    entries.sort_by_key(|page| page.get("index").and_then(Value::as_i64).unwrap_or(0));
    let mut images = Vec::new();
    for page in entries {
        let Some(info) = page.pointer("/imageinfo/0") else {
            continue;
        };
        let Some(image_url) = str_of(info.get("url")) else {
            continue;
        };
        if let Some(mime) = str_of(info.get("mime")) {
            if !["image/jpeg", "image/png", "image/webp"].contains(&mime.as_str()) {
                continue;
            }
        }
        let meta = info.get("extmetadata");
        let field = |name: &str| {
            let raw = str_of(meta.and_then(|m| m.get(name)).and_then(|v| v.get("value")));
            plain_text(raw.as_deref())
        };
        let title = field("ObjectName").or_else(|| {
            str_of(page.get("title")).map(|t| t.strip_prefix("File:").unwrap_or(&t).to_string())
        });
        images.push(RawImage {
            provider_id: "wikimedia",
            title,
            creator: field("Artist"),
            license: field("LicenseShortName"),
            license_url: field("LicenseUrl"),
            source_url: str_of(info.get("descriptionurl")),
            image_url,
            thumbnail_url: str_of(info.get("thumburl")),
            width: num_of(info.get("width")),
            height: num_of(info.get("height")),
        });
    }
    images
}

fn query_string(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Tests: `FORGA_IMAGE_SEARCH_TEST_URL` replaces the two providers by `<url>/openverse` and `<url>/commons` (a fake
/// server, no internet). Only with `FORGA_IMPORT_URL_ALLOW_PRIVATE=true` and never in production.
fn provider_test_base() -> Option<String> {
    let production = std::env::var("FORGA_STAGE").map(|s| s == "production").unwrap_or(false);
    if production || !allow_private() {
        return None;
    }
    std::env::var("FORGA_IMAGE_SEARCH_TEST_URL").ok().map(|u| u.trim_end_matches('/').to_string()).filter(|u| !u.is_empty())
}

async fn get_json(url: &str) -> Result<Value, UrlImportError> {
    let fetched = safe_fetch(
        url,
        &SafeFetchOptions {
            accept: "application/json".to_string(),
            user_agent: IMAGE_USER_AGENT.to_string(),
            protocols: if provider_test_base().is_some() { vec!["https", "http"] } else { vec!["https"] },
            allow_private: provider_test_base().is_some(),
            max_bytes: 2 * 1024 * 1024,
            timeout_ms: 10_000,
            ..SafeFetchOptions::default()
        },
    )
    .await?;
    serde_json::from_slice(&fetched.body).map_err(|_| UrlImportError {
        code: "imageSearch.unavailable",
        params: None,
    })
}

async fn search_openverse(query: &str, limit: usize) -> Result<Vec<RawImage>, UrlImportError> {
    let url = format!(
        "{}?{}",
        provider_test_base().map(|b| format!("{b}/openverse")).unwrap_or_else(|| "https://api.openverse.org/v1/images/".to_string()),
        query_string(&[
            ("q", query.to_string()),
            ("page_size", (limit * 2).to_string()),
            ("license_type", "commercial,modification".to_string()),
            ("mature", "false".to_string()),
        ])
    );
    Ok(parse_openverse(&get_json(&url).await?))
}

async fn search_commons(query: &str, limit: usize) -> Result<Vec<RawImage>, UrlImportError> {
    let url = format!(
        "{}?{}",
        provider_test_base().map(|b| format!("{b}/commons")).unwrap_or_else(|| "https://commons.wikimedia.org/w/api.php".to_string()),
        query_string(&[
            ("action", "query".to_string()),
            ("format", "json".to_string()),
            ("generator", "search".to_string()),
            ("gsrsearch", format!("{query} filetype:bitmap")),
            ("gsrnamespace", "6".to_string()),
            ("gsrlimit", (limit * 2).to_string()),
            ("prop", "imageinfo".to_string()),
            ("iiprop", "url|extmetadata|size|mime".to_string()),
            ("iiurlwidth", "320".to_string()),
        ])
    );
    Ok(parse_commons(&get_json(&url).await?))
}

/// 3 = public domain, 2 = attribution (CC BY, CC BY-SA), 0 = anything else (not offered).
pub fn license_rank(license: Option<&str>) -> i32 {
    let text = license.unwrap_or("").to_lowercase().replace(['-', '_'], " ");
    let text = text.trim();
    let word_start = |prefix: &str| {
        text.strip_prefix(prefix)
            .map(|rest| rest.chars().next().map(|c| !(c.is_alphanumeric() || c == '_')).unwrap_or(true))
            .unwrap_or(false)
    };
    if word_start("cc0") || word_start("pdm") || text.starts_with("public domain") || word_start("pd") {
        return 3;
    }
    if let Some(rest) = text.strip_prefix("cc by") {
        let rest = rest.strip_prefix(" sa").unwrap_or(rest);
        let version_ok = rest.is_empty() || (rest.starts_with(' ') && rest[1..].starts_with(|c: char| c.is_ascii_digit()));
        let restricted = text.split(|c: char| !c.is_alphanumeric()).any(|w| w == "nc" || w == "nd");
        if version_ok && !restricted {
            return 2;
        }
    }
    0
}

fn forbidden_extension(url: &str) -> bool {
    let lower = url.to_lowercase();
    for (i, _) in lower.match_indices('.') {
        let rest = &lower[i + 1..];
        for ext in ["svg", "gif", "tiff", "tif", "pdf", "ogv", "webm", "xcf"] {
            if let Some(after) = rest.strip_prefix(ext) {
                if after.is_empty() || after.starts_with('?') || after.starts_with('#') {
                    return true;
                }
            }
        }
    }
    false
}

/// Filters and orders candidates: only permissive licences, no svg/gif/tif, at least 400 px wide (unknown sizes
/// are kept but ranked lower), public domain before attribution, landscape or square before portrait. The order of
/// the provider (relevance) decides between equals.
pub fn rank_candidates(images: &[RawImage]) -> Vec<RawImage> {
    let mut scored: Vec<(i64, usize, &RawImage)> = images
        .iter()
        .enumerate()
        .filter(|(_, image)| {
            license_rank(image.license.as_deref()) > 0
                && !forbidden_extension(&image.image_url)
                && image.width.map(|w| w >= MIN_WIDTH).unwrap_or(true)
        })
        .map(|(index, image)| {
            let ratio = match (image.width, image.height) {
                (Some(w), Some(h)) if w != 0 && h != 0 => Some(w as f64 / h as f64),
                _ => None,
            };
            let ratio_score = match ratio {
                None => 0,
                Some(r) if (0.9..=2.0).contains(&r) => 2,
                Some(r) if r >= 0.6 => 1,
                Some(_) => 0,
            };
            let score = license_rank(image.license.as_deref()) as i64 + ratio_score + i64::from(image.width.is_some());
            (score, index, image)
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, image)| image.clone()).collect()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() && value.is_char_boundary(i + 1) && value.is_char_boundary(i + 3) {
            if let Ok(byte) = u8::from_str_radix(&value[i + 1..i + 3], 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// File name for a downloaded image: the base name of the address if it is plain, else `image.<ext>`.
pub fn image_file_name(url: &reqwest::Url, content_type: &str) -> String {
    let extension = match content_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        _ => "webp",
    };
    let last = url.path().rsplit('/').next().unwrap_or("");
    let base: String = percent_decode(last)
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .take(120)
        .collect();
    if base.is_empty() || base.starts_with('.') {
        return format!("image.{extension}");
    }
    let lower = base.to_lowercase();
    let has_extension = if extension == "jpg" {
        lower.ends_with(".jpg") || lower.ends_with(".jpeg")
    } else {
        lower.ends_with(&format!(".{extension}"))
    };
    if has_extension {
        return base;
    }
    // Replace a trailing `.xyz` (1 to 5 letters or digits) by the real extension.
    let stem = match base.rfind('.') {
        Some(dot) if (2..=6).contains(&(base.len() - dot)) && base[dot + 1..].chars().all(|c| c.is_ascii_alphanumeric()) => &base[..dot],
        _ => base.as_str(),
    };
    format!("{stem}.{extension}")
}

struct Downloaded {
    data: Vec<u8>,
    content_type: &'static str,
    file_name: String,
}

/// Downloads a photo (png, jpeg, webp, up to 10 MB), checked by its content, not by the declared type.
async fn download_image(raw: &str, https_only: bool, max_bytes: usize) -> Result<Downloaded, UrlImportError> {
    let private = allow_private();
    let fetched = safe_fetch(
        raw,
        &SafeFetchOptions {
            accept: "image/png, image/jpeg, image/webp, image/*;q=0.5".to_string(),
            user_agent: IMAGE_USER_AGENT.to_string(),
            protocols: if https_only && !private { vec!["https"] } else { vec!["https", "http"] },
            allow_private: private,
            max_bytes,
            ..SafeFetchOptions::default()
        },
    )
    .await?;
    let content_type = sniff_image_type(&fetched.body).ok_or(UrlImportError {
        code: "attachments.urlNotImage",
        params: None,
    })?;
    let file_name = image_file_name(&fetched.url, content_type);
    Ok(Downloaded {
        data: fetched.body,
        content_type,
        file_name,
    })
}

/// Maps address errors to HTTP 400; `imports.url*` become `attachments.url*` (their texts speak of images).
fn as_http(error: UrlImportError) -> ForgaError {
    let code = match error.code.strip_prefix("imports.url") {
        Some(rest) => format!("attachments.url{rest}"),
        None => error.code.to_string(),
    };
    let mut err = ForgaError::bad_request(code);
    if let Some(params) = error.params {
        err = err.with_params(params);
    }
    err
}

/// Ranked results of the first provider that has usable ones. `imageSearch.unavailable` if no provider answered.
async fn search(query: &str, limit: usize) -> ApiResult<Vec<RawImage>> {
    let mut answered = false;
    for provider in ["openverse", "wikimedia"] {
        let found = match provider {
            "openverse" => search_openverse(query, limit).await,
            _ => search_commons(query, limit).await,
        };
        // Timeout, rate limit or outage: try the next provider.
        if let Ok(images) = found {
            answered = true;
            let ranked: Vec<RawImage> = rank_candidates(&images).into_iter().take(limit).collect();
            if !ranked.is_empty() {
                return Ok(ranked);
            }
        }
    }
    if !answered {
        return Err(ForgaError::bad_request("imageSearch.unavailable"));
    }
    Ok(Vec::new())
}

/// Loads the preview image of each result through the server; results without a usable preview are dropped.
async fn candidates(query: &str) -> ApiResult<Vec<Value>> {
    let raw = search(query, RESULTS).await?;
    let loads = raw.into_iter().map(|image| async move {
        let thumbnail_url = image.thumbnail_url.clone()?;
        let loaded = download_image(&thumbnail_url, true, THUMBNAIL_MAX_BYTES).await.ok()?;
        let mut object = match image.source() {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        object.insert("imageUrl".into(), json!(image.image_url));
        object.insert(
            "thumbnail".into(),
            json!(format!(
                "data:{};base64,{}",
                loaded.content_type,
                base64::engine::general_purpose::STANDARD.encode(&loaded.data)
            )),
        );
        object.insert("width".into(), json!(image.width));
        object.insert("height".into(), json!(image.height));
        Some(Value::Object(object))
    });
    Ok(futures_join_all(loads).await.into_iter().flatten().collect())
}

/// Runs the futures one after the other (the result order matches the input; at most 8 small downloads).
async fn futures_join_all<F: std::future::Future<Output = Option<Value>>>(items: impl IntoIterator<Item = F>) -> Vec<Option<Value>> {
    let handles: Vec<_> = items.into_iter().collect();
    let mut out = Vec::with_capacity(handles.len());
    for future in handles {
        out.push(future.await);
    }
    out
}

async fn apply(auth: &AuthState, user: &crate::auth::AuthedUser, owner_type: &str, owner_id: &str, request: &Value) -> ApiResult<Value> {
    let image_url = request.get("imageUrl").and_then(Value::as_str).unwrap_or_default();
    let downloaded = download_image(image_url, true, ATTACHMENT_MAX_SIZE).await.map_err(as_http)?;
    let mut source = request.clone();
    if let Some(object) = source.as_object_mut() {
        object.remove("imageUrl");
    }
    store(
        auth,
        user,
        owner_type,
        owner_id,
        NewFile {
            file_name: downloaded.file_name,
            content_type: downloaded.content_type.to_string(),
            data: downloaded.data,
            source: Some(source),
        },
    )
    .await
}

/// Takes over the best result that can be downloaded.
async fn auto(auth: &AuthState, user: &crate::auth::AuthedUser, owner_type: &str, owner_id: &str, query: &str) -> ApiResult<Value> {
    let raw = search(query, RESULTS).await?;
    for image in raw {
        let source = image.source();
        let mut request = source.clone();
        request["imageUrl"] = json!(image.image_url);
        match apply(auth, user, owner_type, owner_id, &request).await {
            Ok(attachment) => return Ok(json!({ "attachment": attachment, "source": source })),
            Err(error) => {
                // Wrong access or limits are not the fault of this result.
                let code = error.body.code.as_str();
                if error.status == StatusCode::FORBIDDEN || code == "attachments.tooMany" || code == "attachments.type" {
                    return Err(error);
                }
            }
        }
    }
    Err(ForgaError::bad_request("imageSearch.noResult"))
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/attachments/capabilities", get(capabilities))
        .route("/api/core/attachments/from-url", post(from_url))
        .route("/api/core/attachments/image-search", get(image_search))
        .route("/api/core/attachments/image-search/apply", post(image_apply))
        .route("/api/core/attachments/image-search/auto", post(image_auto))
        .with_state(auth)
}

#[derive(Debug, Deserialize)]
struct OwnerQuery {
    #[serde(rename = "type")]
    owner_type: Option<String>,
    id: Option<String>,
    q: Option<String>,
}

fn require_search() -> ApiResult<()> {
    if image_search_enabled() {
        Ok(())
    } else {
        Err(ForgaError::new(StatusCode::FORBIDDEN, "imageSearch.disabled"))
    }
}

async fn capabilities(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    require_user(&auth, &jar, &headers).await?;
    Ok(Json(json!({ "imageSearch": image_search_enabled() })))
}

fn trimmed_len(value: Option<&Value>, key: &str, min: usize, max: usize) -> Result<String, ForgaError> {
    let text = value.and_then(Value::as_str).map(str::trim).unwrap_or("");
    let length = text.chars().count();
    if length < min || length > max {
        return Err(validation_failed(json!([{ "path": [key], "code": "too_small_or_big", "message": "invalid" }])));
    }
    Ok(text.to_string())
}

async fn from_url(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<OwnerQuery>,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    let url = trimmed_len(body.get("url"), "url", 1, 2048)?;
    let owner_type = query.owner_type.unwrap_or_default();
    let owner_id = query.id.unwrap_or_default();
    require_access(&auth, &user, &owner_type, &owner_id, "write").await?;
    let downloaded = download_image(&url, false, ATTACHMENT_MAX_SIZE).await.map_err(as_http)?;
    let stored = store(
        &auth,
        &user,
        &owner_type,
        &owner_id,
        NewFile {
            file_name: downloaded.file_name,
            content_type: downloaded.content_type.to_string(),
            data: downloaded.data,
            source: None,
        },
    )
    .await?;
    Ok((StatusCode::CREATED, Json(stored)))
}

async fn image_search(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<OwnerQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_search()?;
    let owner_type = query.owner_type.unwrap_or_default();
    let owner_id = query.id.unwrap_or_default();
    require_access(&auth, &user, &owner_type, &owner_id, "write").await?;
    let q = query.q.unwrap_or_default();
    let q = q.trim();
    if !(2..=200).contains(&q.chars().count()) {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    Ok(Json(Value::Array(candidates(q).await?)))
}

async fn image_apply(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<OwnerQuery>,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_search()?;
    let owner_type = query.owner_type.unwrap_or_default();
    let owner_id = query.id.unwrap_or_default();
    // Body: an `AttachmentSource` plus `imageUrl`; `null` source fields are allowed.
    let mut request = Map::new();
    request.insert("imageUrl".into(), json!(trimmed_len(body.get("imageUrl"), "imageUrl", 1, 2048)?));
    request.insert("providerId".into(), json!(trimmed_len(body.get("providerId"), "providerId", 0, 40)?));
    for (key, max) in [("title", 300), ("creator", 300), ("license", 100), ("licenseUrl", 2048), ("sourceUrl", 2048)] {
        match body.get(key) {
            Some(Value::Null) | None => request.insert(key.into(), Value::Null),
            Some(Value::String(text)) if text.chars().count() <= max => request.insert(key.into(), json!(text)),
            _ => return Err(validation_failed(json!([{ "path": [key], "code": "invalid", "message": "invalid" }]))),
        };
    }
    require_access(&auth, &user, &owner_type, &owner_id, "write").await?;
    Ok((StatusCode::CREATED, Json(apply(&auth, &user, &owner_type, &owner_id, &Value::Object(request)).await?)))
}

async fn image_auto(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<OwnerQuery>,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_search()?;
    let q = trimmed_len(body.get("q"), "q", 2, 200)?;
    let owner_type = query.owner_type.unwrap_or_default();
    let owner_id = query.id.unwrap_or_default();
    require_access(&auth, &user, &owner_type, &owner_id, "write").await?;
    Ok((StatusCode::CREATED, Json(auto(&auth, &user, &owner_type, &owner_id, &q).await?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(license: &str, width: Option<i64>, height: Option<i64>, url: &str) -> RawImage {
        RawImage {
            provider_id: "openverse",
            title: None,
            creator: None,
            license: Some(license.to_string()),
            license_url: None,
            source_url: None,
            image_url: url.to_string(),
            thumbnail_url: None,
            width,
            height,
        }
    }

    #[test]
    fn licences_rank_like_nest() {
        assert_eq!(license_rank(Some("CC0 1.0")), 3);
        assert_eq!(license_rank(Some("Public domain")), 3);
        assert_eq!(license_rank(Some("CC BY 4.0")), 2);
        assert_eq!(license_rank(Some("CC BY-SA 3.0")), 2);
        assert_eq!(license_rank(Some("CC BY-NC 4.0")), 0);
        assert_eq!(license_rank(Some("CC BY-ND 2.0")), 0);
        assert_eq!(license_rank(Some("All rights reserved")), 0);
        assert_eq!(license_rank(None), 0);
    }

    #[test]
    fn candidates_are_filtered_and_ordered() {
        let ranked = rank_candidates(&[
            raw("CC BY 4.0", Some(1200), Some(800), "https://x/a.jpg"),
            raw("CC0 1.0", Some(1200), Some(800), "https://x/b.png"),
            raw("CC0 1.0", Some(200), Some(200), "https://x/c.png"),
            raw("CC0 1.0", Some(1200), Some(800), "https://x/d.svg"),
            raw("CC BY-NC 4.0", Some(1200), Some(800), "https://x/e.jpg"),
        ]);
        let urls: Vec<&str> = ranked.iter().map(|i| i.image_url.as_str()).collect();
        assert_eq!(urls, vec!["https://x/b.png", "https://x/a.jpg"]);
    }

    #[test]
    fn openverse_and_commons_answers_are_parsed() {
        let openverse = json!({ "results": [{ "url": "https://x/a.jpg", "license": "by-sa", "license_version": "4.0", "thumbnail": "https://x/t.jpg", "width": 800, "height": 600 }] });
        let images = parse_openverse(&openverse);
        assert_eq!(images[0].license.as_deref(), Some("CC BY-SA 4.0"));
        let commons = json!({ "query": { "pages": { "1": { "index": 1, "title": "File:Leiter.jpg", "imageinfo": [{ "url": "https://x/l.jpg", "mime": "image/jpeg", "extmetadata": { "Artist": { "value": "<a href=\"x\">Max</a> &amp; Co" } } }] } } } });
        let images = parse_commons(&commons);
        assert_eq!(images[0].creator.as_deref(), Some("Max & Co"));
        assert_eq!(images[0].title.as_deref(), Some("Leiter.jpg"));
    }

    #[test]
    fn file_names_follow_the_content_type() {
        let url = reqwest::Url::parse("https://x/dir/Einsatz%20Hose.JPG?v=1").unwrap();
        assert_eq!(image_file_name(&url, "image/jpeg"), "Einsatz_Hose.JPG");
        let url = reqwest::Url::parse("https://x/photo.php").unwrap();
        assert_eq!(image_file_name(&url, "image/png"), "photo.png");
        let url = reqwest::Url::parse("https://x/").unwrap();
        assert_eq!(image_file_name(&url, "image/webp"), "image.webp");
    }
    #[test]
    fn openverse_maps_results_and_builds_licence_name() {
        let images = parse_openverse(&json!({ "results": [
            { "url": "https://x.org/a.jpg", "title": "A", "creator": "Bob", "license": "by-sa", "license_version": "4.0", "license_url": "https://cc/by-sa", "foreign_landing_url": "https://x.org/a", "thumbnail": "https://api/t/a", "width": 800, "height": 600 },
            { "url": "https://x.org/b.png", "license": "cc0", "license_version": "1.0" },
            { "title": "without url" }
        ] }));
        assert_eq!(images.len(), 2);
        let first = &images[0];
        assert_eq!(first.provider_id, "openverse");
        assert_eq!(first.license.as_deref(), Some("CC BY-SA 4.0"));
        assert_eq!(first.creator.as_deref(), Some("Bob"));
        assert_eq!(first.source_url.as_deref(), Some("https://x.org/a"));
        assert_eq!(first.thumbnail_url.as_deref(), Some("https://api/t/a"));
        assert_eq!(first.width, Some(800));
        assert_eq!(images[1].license.as_deref(), Some("CC0 1.0"));
        assert_eq!(images[1].creator, None);
        assert_eq!(images[1].title, None);
        assert_eq!(parse_openverse(&json!({})).len() + parse_openverse(&Value::Null).len(), 0);
    }

    #[test]
    fn commons_maps_pages_in_search_order_strips_html_and_skips_non_bitmaps() {
        let images = parse_commons(&json!({ "query": { "pages": {
            "2": { "index": 2, "title": "File:Second.png", "imageinfo": [{ "url": "https://u/2.png", "mime": "image/png", "width": 900, "height": 900, "descriptionurl": "https://c/2", "extmetadata": {} }] },
            "1": { "index": 1, "title": "File:First.jpg", "imageinfo": [{ "url": "https://u/1.jpg", "thumburl": "https://u/t/1.jpg", "mime": "image/jpeg", "width": 3000, "height": 2000, "descriptionurl": "https://c/1",
                "extmetadata": { "Artist": { "value": "<a href=\"x\">Jane &amp; Joe</a>" }, "LicenseShortName": { "value": "CC BY-SA 4.0" }, "LicenseUrl": { "value": "https://cc/by-sa" } } }] },
            "3": { "index": 3, "title": "File:Drawing.svg", "imageinfo": [{ "url": "https://u/3.svg", "mime": "image/svg+xml" }] }
        } } }));
        let urls: Vec<&str> = images.iter().map(|i| i.image_url.as_str()).collect();
        assert_eq!(urls, vec!["https://u/1.jpg", "https://u/2.png"]);
        assert_eq!(images[0].provider_id, "wikimedia");
        assert_eq!(images[0].creator.as_deref(), Some("Jane & Joe"));
        assert_eq!(images[0].license.as_deref(), Some("CC BY-SA 4.0"));
        assert_eq!(images[0].title.as_deref(), Some("First.jpg"));
        assert_eq!(images[0].thumbnail_url.as_deref(), Some("https://u/t/1.jpg"));
        assert!(parse_commons(&json!({})).is_empty());
    }

    #[test]
    fn plain_text_removes_markup() {
        assert_eq!(plain_text(Some("<b>a</b>  &lt;b&gt;")).as_deref(), Some("a <b>"));
    }

    #[test]
    fn licence_rank_covers_all_licence_names() {
        for (license, rank) in [("CC0 1.0", 3), ("PDM 1.0", 3), ("Public domain", 3), ("CC BY 4.0", 2), ("CC BY-SA 3.0", 2), ("CC BY-NC 4.0", 0), ("CC BY-ND 2.0", 0), ("All rights reserved", 0)] {
            assert_eq!(license_rank(Some(license)), rank, "{license}");
        }
        assert_eq!(license_rank(None), 0);
    }

    #[test]
    fn unsuitable_candidates_are_dropped() {
        let ranked = rank_candidates(&[
            raw("CC BY 4.0", Some(1200), Some(800), "https://x/a.svg"),
            raw("CC BY 4.0", Some(1200), Some(800), "https://x/a.gif"),
            raw("CC BY 4.0", Some(200), Some(150), "https://x/small.jpg"),
            raw("CC BY-NC 4.0", Some(1200), Some(800), "https://x/nc.jpg"),
            raw("CC BY 4.0", Some(1200), Some(800), "https://x/ok.jpg"),
        ]);
        let urls: Vec<&str> = ranked.iter().map(|i| i.image_url.as_str()).collect();
        assert_eq!(urls, vec!["https://x/ok.jpg"]);
    }

    #[test]
    fn public_domain_and_landscape_come_first_provider_order_breaks_ties() {
        let ranked = rank_candidates(&[
            raw("CC BY 4.0", Some(800), Some(1600), "https://x/portrait.jpg"),
            raw("CC BY 4.0", Some(1200), Some(800), "https://x/by1.jpg"),
            raw("CC0 1.0", Some(1200), Some(800), "https://x/cc0.jpg"),
            raw("CC BY 4.0", Some(1200), Some(800), "https://x/by2.jpg"),
        ]);
        let urls: Vec<&str> = ranked.iter().map(|i| i.image_url.as_str()).collect();
        assert_eq!(urls, vec!["https://x/cc0.jpg", "https://x/by1.jpg", "https://x/by2.jpg", "https://x/portrait.jpg"]);
    }

    #[test]
    fn file_name_is_safe_for_jpeg_extension_variants() {
        let url = reqwest::Url::parse("https://x.org/a/Helm%20Typ%201.jpeg?x=1").unwrap();
        assert_eq!(image_file_name(&url, "image/jpeg"), "Helm_Typ_1.jpeg");
    }
}
