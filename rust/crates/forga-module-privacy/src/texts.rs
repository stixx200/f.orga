//! Privacy text blocks (Nest `PrivacyTextsController`): setting `privacy.texts`, versioned change and review.
//! Changing or reviewing a block publishes a new privacy-notice version when the composed text differs.

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use forga_core::access::assert_version;
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use forga_core::guard::require_permission;
use forga_core::history::HistoryActor;
use forga_core::validate::{invalid, parse_body, text};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::notice::{is_text_key, privacy_texts, publish_if_changed};
use crate::write::{audit, authorize, iso, not_found, save_setting, PRIVACY_MANAGE};

const SECTION: &str = "privacy.texts";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/privacy/texts", get(list))
        .route("/api/privacy/texts/{key}", put(change))
        .route("/api/privacy/texts/{key}/review", post(review))
        .with_state(auth)
}

async fn list(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = forga_core::guard::require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PRIVACY_MANAGE).await?;
    Ok(Json(privacy_texts(&auth.db.pool).await?))
}

#[derive(Deserialize)]
struct TextBody {
    text: Option<Localized>,
    version: Option<i32>,
}

#[derive(Deserialize)]
struct Localized {
    de: Option<String>,
    en: Option<String>,
}

#[derive(Deserialize)]
struct VersionBody {
    version: Option<i32>,
}

async fn change(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(key): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    if !is_text_key(&key) {
        return Err(invalid("key", "Invalid option"));
    }
    let input: TextBody = parse_body(body)?;
    let de = text(
        "text.de",
        &input.text.as_ref().and_then(|t| t.de.clone()).unwrap_or_default(),
        20_000,
    )?;
    let en = text(
        "text.en",
        &input.text.as_ref().and_then(|t| t.en.clone()).unwrap_or_default(),
        20_000,
    )?;
    if de.is_empty() {
        return Err(invalid("text.de", "Too small: expected string to have >=1 characters"));
    }
    if en.is_empty() {
        return Err(invalid("text.en", "Too small: expected string to have >=1 characters"));
    }
    let texts = privacy_texts(&auth.db.pool).await?;
    let block = texts.get(&key).cloned().unwrap_or(json!({}));
    let current_version = block.get("version").and_then(Value::as_i64).unwrap_or(1) as i32;
    assert_version(current_version, input.version)?;
    let same = block.get("text").and_then(|t| t.get("de")).and_then(Value::as_str) == Some(de.as_str())
        && block.get("text").and_then(|t| t.get("en")).and_then(Value::as_str) == Some(en.as_str());
    if same {
        return Ok(Json(texts));
    }
    let new_version = current_version + 1;
    let mut next = texts;
    next[&key] = json!({
        "text": { "de": de, "en": en },
        "version": new_version,
        "changedAt": iso(chrono::Utc::now()),
        "changedBy": user.display_name,
        "reviewedAt": null,
        "reviewedBy": null,
    });
    let mut tx = auth.db.pool.begin().await?;
    save_setting(&mut tx, &user, SECTION, next).await?;
    tx.commit().await?;
    audit(
        &auth.db.pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.text-changed",
        json!({ "key": key, "version": new_version }),
    )
    .await?;
    let _ = publish_if_changed(&auth.db.pool, &HistoryActor::from(&user)).await?;
    Ok(Json(privacy_texts(&auth.db.pool).await?))
}

async fn review(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(key): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers, PRIVACY_MANAGE).await?;
    if !is_text_key(&key) {
        return Err(invalid("key", "Invalid option"));
    }
    let input: VersionBody = parse_body(body).unwrap_or(VersionBody { version: None });
    let texts = privacy_texts(&auth.db.pool).await?;
    let block = texts.get(&key).cloned().unwrap_or(json!({}));
    let current_version = block.get("version").and_then(Value::as_i64).unwrap_or(1) as i32;
    assert_version(current_version, input.version)?;
    let mut next = texts;
    let mut reviewed = block;
    reviewed["reviewedAt"] = json!(iso(chrono::Utc::now()));
    reviewed["reviewedBy"] = json!(user.display_name);
    next[&key] = reviewed;
    let mut tx = auth.db.pool.begin().await?;
    save_setting(&mut tx, &user, SECTION, next).await?;
    tx.commit().await?;
    audit(
        &auth.db.pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.text-reviewed",
        json!({ "key": key, "version": current_version }),
    )
    .await?;
    let _ = publish_if_changed(&auth.db.pool, &HistoryActor::from(&user)).await?;
    Ok(Json(privacy_texts(&auth.db.pool).await?))
}
