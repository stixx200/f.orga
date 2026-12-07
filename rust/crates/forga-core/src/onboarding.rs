//! Onboarding checklist + security status (Nest `settings/onboarding.ts`, `security/security-status.ts`).

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use serde_json::{json, Value};
use crate::auth::{AuthState, SecuritySettings};
use crate::crypto::server_key;
use crate::error::{ApiResult, ForgaError};
use crate::guard::{require_permission, require_user};
use crate::modules_api::{
    self, module_onboarding_label, module_onboarding_settings_keys, module_settings_in_onboarding,
};

type ItemsFuture = Pin<Box<dyn Future<Output = Vec<Value>> + Send>>;
type ItemsFn = Arc<dyn Fn(AuthState) -> ItemsFuture + Send + Sync>;

struct Provider {
    module: String,
    items: ItemsFn,
}

fn providers() -> &'static RwLock<Vec<Provider>> {
    static P: OnceLock<RwLock<Vec<Provider>>> = OnceLock::new();
    P.get_or_init(|| RwLock::new(Vec::new()))
}

/// Nest `OnboardingRegistry.register`.
pub fn register_provider<F, Fut>(module: &str, items: F)
where
    F: Fn(AuthState) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Vec<Value>> + Send + 'static,
{
    if let Ok(mut reg) = providers().write() {
        reg.push(Provider {
            module: module.to_string(),
            items: Arc::new(move |auth| Box::pin(items(auth))),
        });
    }
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/onboarding", get(onboarding))
        .route("/api/core/security/status", get(security_status))
        .with_state(auth)
}

pub fn request_secure(auth: &AuthState, headers: &HeaderMap) -> bool {
    // Nest `req.secure` / Express: only behind a trusted proxy (`FORGA_TRUST_PROXY`) the header counts.
    auth.config.trust_proxy.is_some()
        && headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').next().unwrap_or("").trim().eq_ignore_ascii_case("https"))
        .unwrap_or(false)
}

pub async fn public_url(auth: &AuthState) -> String {
    let brigade: Option<Value> =
        sqlx::query_scalar("select value from core.setting where section = 'brigade'")
            .fetch_optional(&auth.db.pool)
            .await
            .ok()
            .flatten();
    brigade
        .as_ref()
        .and_then(|v| v.get("publicUrl"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| auth.config.public_url.clone())
        .unwrap_or_default()
}

async fn onboarding(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    // Holding the permission suffices (no step-up), Nest `user.holds`.
    let holds_settings = user.permissions.contains_key("core.settings.manage")
        || user.locked_permissions.contains_key("core.settings.manage");
    let holds_users = user.permissions.contains_key("core.users.manage")
        || user.locked_permissions.contains_key("core.users.manage");
    if !holds_settings && !holds_users {
        let mut err = ForgaError::new(axum::http::StatusCode::FORBIDDEN, "auth.forbidden");
        err.body.permissions = Some(vec![
            "core.settings.manage".into(),
            "core.users.manage".into(),
        ]);
        return Err(err);
    }

    let brigade: Option<Value> =
        sqlx::query_scalar("select value from core.setting where section = 'brigade'")
            .fetch_optional(&auth.db.pool)
            .await?;
    let smtp: Option<Value> =
        sqlx::query_scalar("select value from core.setting where section = 'smtp'")
            .fetch_optional(&auth.db.pool)
            .await?;
    let security = SecuritySettings::from_value(
        sqlx::query_scalar::<_, Value>("select value from core.setting where section = 'security'")
            .fetch_optional(&auth.db.pool)
            .await?
            .as_ref(),
    );

    let mut items: Vec<Value> = Vec::new();
    if auth.config.stage != "development" {
        items.push(json!({
            "key": "https",
            "done": request_secure(&auth, &headers),
            "to": "/admin/settings?tab=security",
        }));
    }
    let public = public_url(&auth).await;
    items.push(json!({
        "key": "publicUrl",
        "done": !public.is_empty(),
        "to": "/admin/settings",
    }));
    let mail_memory = std::env::var("FORGA_MAIL_TRANSPORT").ok().as_deref() == Some("memory");
    let smtp_done = mail_memory
        || smtp.as_ref().is_some_and(|s| {
            !s.get("host").and_then(Value::as_str).unwrap_or("").is_empty()
                && !s.get("sender").and_then(Value::as_str).unwrap_or("").is_empty()
        });
    items.push(json!({
        "key": "smtp",
        "done": smtp_done,
        "to": "/admin/settings?tab=smtp",
    }));
    items.push(json!({
        "key": "secretKey",
        "done": !security.mfa_enabled || server_key(auth.config.secret_key.as_deref()).is_some(),
        "to": "/profile",
    }));

    let inactive = modules_api::inactive_ids(&auth.db.pool).await?;
    if !inactive.contains("masterdata") {
        let departments: i64 =
            sqlx::query_scalar("select count(*) from masterdata.department")
                .fetch_one(&auth.db.pool)
                .await
                .unwrap_or(0);
        let catalogs: i64 =
            sqlx::query_scalar("select count(*) from masterdata.catalog_entry")
                .fetch_one(&auth.db.pool)
                .await
                .unwrap_or(0);
        items.push(json!({
            "key": "departments",
            "done": departments > 0,
            "to": "/masterdata/organization",
        }));
        items.push(json!({
            "key": "catalogs",
            "done": catalogs > 0,
            "to": "/masterdata/catalogs",
        }));
    }

    let stored: HashSet<String> =
        sqlx::query_scalar("select section from core.setting")
            .fetch_all(&auth.db.pool)
            .await?
            .into_iter()
            .collect();
    for id in modules_api::installed_ids() {
        // Nest: inactive, no settings map, or nav `onboarding: false` (privacy / mp-feuer).
        if inactive.contains(id) || !module_settings_in_onboarding(id) {
            continue;
        }
        // Nest: `Object.keys(settings).some((section) => stored.has(section))` + settings-nav `label`.
        let keys = module_onboarding_settings_keys(id).unwrap_or(&[]);
        let done = keys.iter().any(|section| stored.contains(*section));
        let mut item = json!({
            "key": format!("module:{id}"),
            "done": done,
            "to": format!("/{id}/settings"),
        });
        if let Some(label) = module_onboarding_label(id) {
            item.as_object_mut().unwrap().insert("label".into(), label);
        }
        items.push(item);
    }

    let provider_list: Vec<_> = providers()
        .read()
        .map_err(|_| ForgaError::new(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?
        .iter()
        .filter(|p| !inactive.contains(&p.module))
        .map(|p| (p.items.clone(), p.module.clone()))
        .collect();
    for (items_fn, _) in provider_list {
        items.extend(items_fn(auth.clone()).await);
    }

    let users: i64 = sqlx::query_scalar(r#"select count(*) from core."user" where technical = false"#)
        .fetch_one(&auth.db.pool)
        .await?;
    items.push(json!({
        "key": "users",
        "done": users > 1,
        "to": "/admin/users",
    }));

    let _ = brigade;
    Ok(Json(Value::Array(items)))
}

async fn security_status(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, "core.settings.manage").await?;
    let https = request_secure(&auth, &headers);
    let public = public_url(&auth).await;
    let public_url_https = public.to_ascii_lowercase().starts_with("https://");
    let secure_cookies = auth.config.secure_cookies || https || public_url_https;
    Ok(Json(json!({
        "stage": auth.config.stage,
        "https": https,
        "publicUrlHttps": public_url_https,
        "secureCookies": secure_cookies,
    })))
}
