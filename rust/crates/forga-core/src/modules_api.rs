//! Module activation / shell listing (Nest `module/modules.ts`).
//!
//! Also hosts Nest `ModuleGateMiddleware`: inactive modules answer `404 modules.inactive` on
//! `/api/<module-id>/…` (same decode/case rules as Express). Non-module first segments (`core`,
//! `docs`, `health`, …) pass through because they are never in `inactiveIds`.

use std::collections::HashSet;

use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::AuthState;
use crate::error::{ApiResult, ForgaError};
use crate::guard::{require_csrf_for, require_permission, require_user};

const MODULES_MANAGE: &str = "core.modules.manage";

#[derive(Clone, Copy)]
struct Manifest {
    id: &'static str,
    name_de: &'static str,
    name_en: &'static str,
    version: &'static str,
    requires: &'static [&'static str],
    optional: &'static [&'static str],
    remote: Option<&'static str>,
    exposed: Option<&'static str>,
    kiosk_path: Option<&'static str>,
    kiosk_exposed: Option<&'static str>,
}

/// Name of an installed module (German, English), e.g. for areas named in lists and requests.
pub fn module_name(id: &str) -> Option<(&'static str, &'static str)> {
    MANIFESTS.iter().find(|m| m.id == id).map(|m| (m.name_de, m.name_en))
}

const MANIFESTS: &[Manifest] = &[
    Manifest {
        id: "masterdata",
        name_de: "Stammdaten",
        name_en: "Master data",
        version: "0.1.0",
        requires: &[],
        optional: &[],
        remote: Some("masterdata_web"),
        exposed: Some("./Module"),
        kiosk_path: None,
        kiosk_exposed: None,
    },
    Manifest {
        id: "incidents",
        name_de: "Einsatzberichte",
        name_en: "Incident reports",
        version: "0.1.0",
        requires: &["masterdata"],
        optional: &["equipment", "respiratory-protection", "compensation", "cost-recovery", "duty-officer"],
        remote: Some("incidents_web"),
        exposed: Some("./Module"),
        kiosk_path: None,
        kiosk_exposed: None,
    },
    Manifest {
        id: "training",
        name_de: "Dienste",
        name_en: "Services",
        version: "0.1.0",
        requires: &["masterdata"],
        optional: &["respiratory-protection", "compensation"],
        remote: Some("training_web"),
        exposed: Some("./Module"),
        kiosk_path: None,
        kiosk_exposed: None,
    },
    Manifest {
        id: "respiratory-protection",
        name_de: "Atemschutz",
        name_en: "Respiratory protection",
        version: "0.1.0",
        requires: &["masterdata"],
        optional: &["incidents", "training"],
        remote: Some("respiratory_protection_web"),
        exposed: Some("./Module"),
        kiosk_path: None,
        kiosk_exposed: None,
    },
    Manifest {
        id: "compensation",
        name_de: "Entschädigungen",
        name_en: "Compensation",
        version: "0.1.0",
        requires: &["masterdata"],
        optional: &["incidents", "training", "duty-officer"],
        remote: Some("compensation_web"),
        exposed: Some("./Module"),
        kiosk_path: None,
        kiosk_exposed: None,
    },
    Manifest {
        id: "equipment",
        name_de: "Geräte",
        name_en: "Equipment",
        version: "0.1.0",
        requires: &["masterdata"],
        optional: &["incidents", "training"],
        remote: Some("equipment_web"),
        exposed: Some("./Module"),
        kiosk_path: None,
        kiosk_exposed: None,
    },
    Manifest {
        id: "cost-recovery",
        name_de: "Kostenersatz",
        name_en: "Cost recovery",
        version: "0.1.0",
        requires: &["masterdata", "incidents"],
        optional: &["equipment"],
        remote: Some("cost_recovery_web"),
        exposed: Some("./Module"),
        kiosk_path: None,
        kiosk_exposed: None,
    },
    Manifest {
        id: "promotions",
        name_de: "Beförderungen",
        name_en: "Promotions",
        version: "0.1.0",
        requires: &["masterdata"],
        optional: &[],
        remote: Some("promotions_web"),
        exposed: Some("./Module"),
        kiosk_path: None,
        kiosk_exposed: None,
    },
    Manifest {
        id: "clothing",
        name_de: "Kleiderkammer",
        name_en: "Clothing store",
        version: "0.1.0",
        requires: &["masterdata"],
        optional: &[],
        remote: Some("clothing_web"),
        exposed: Some("./Module"),
        kiosk_path: None,
        kiosk_exposed: None,
    },
    Manifest {
        id: "duty-officer",
        name_de: "Einsatzleiter vom Dienst",
        name_en: "Duty officer",
        version: "0.1.0",
        requires: &["masterdata", "incidents"],
        optional: &["compensation"],
        remote: Some("duty_officer_web"),
        exposed: Some("./Module"),
        kiosk_path: None,
        kiosk_exposed: None,
    },
    Manifest {
        id: "info-terminal",
        name_de: "Infoterminal",
        name_en: "Info terminal",
        version: "0.1.0",
        requires: &["masterdata", "incidents"],
        optional: &["training"],
        remote: Some("info_terminal_web"),
        exposed: Some("./Module"),
        kiosk_path: Some("terminal"),
        kiosk_exposed: Some("./Kiosk"),
    },
    Manifest {
        id: "mp-feuer",
        name_de: "MP-Feuer",
        name_en: "MP-Feuer",
        version: "0.1.0",
        requires: &["masterdata"],
        optional: &["incidents", "training", "respiratory-protection", "equipment", "clothing"],
        remote: Some("mp_feuer_web"),
        exposed: Some("./Module"),
        kiosk_path: None,
        kiosk_exposed: None,
    },
    Manifest {
        id: "mcp",
        name_de: "MCP-Server (KI-Assistenten)",
        name_en: "MCP server (AI assistants)",
        version: "0.1.0",
        requires: &[],
        optional: &["masterdata", "incidents", "training", "respiratory-protection", "equipment"],
        remote: Some("mcp_web"),
        exposed: Some("./Module"),
        kiosk_path: None,
        kiosk_exposed: None,
    },
    Manifest {
        id: "backup",
        name_de: "Datensicherung",
        name_en: "Backup",
        version: "0.1.0",
        requires: &[],
        optional: &[],
        remote: Some("backup_web"),
        exposed: Some("./Module"),
        kiosk_path: None,
        kiosk_exposed: None,
    },
    Manifest {
        id: "privacy",
        name_de: "Datenschutz",
        name_en: "Data protection",
        version: "0.1.0",
        requires: &["masterdata"],
        optional: &[],
        remote: Some("privacy_web"),
        exposed: Some("./Module"),
        kiosk_path: Some("privacy-notice"),
        kiosk_exposed: Some("./Notice"),
    },
    Manifest {
        id: "personal",
        name_de: "Persönlicher Zugang",
        name_en: "Personal access",
        version: "0.1.0",
        requires: &["masterdata"],
        optional: &["respiratory-protection", "incidents", "training", "clothing"],
        remote: Some("personal_web"),
        exposed: Some("./Module"),
        kiosk_path: Some("personal"),
        kiosk_exposed: Some("./Kiosk"),
    },
];

fn frontend_entry(module_id: &str) -> String {
    format!("/modules/{module_id}/remoteEntry.js")
}

fn name_json(m: &Manifest) -> Value {
    json!({ "de": m.name_de, "en": m.name_en })
}

/// Modules that are switched off until an administrator activates them.
const DEFAULT_INACTIVE: &[&str] = &["mcp"];

/// The state a module without a row in `core.module` starts with.
pub fn default_active(id: &str) -> bool {
    !DEFAULT_INACTIVE.contains(&id)
}

pub async fn inactive_ids(pool: &sqlx::PgPool) -> ApiResult<HashSet<String>> {
    let rows: Vec<(String, bool)> = sqlx::query_as("select id, active from core.module").fetch_all(pool).await?;
    let mut inactive: HashSet<String> = rows.iter().filter(|(_, active)| !active).map(|(id, _)| id.clone()).collect();
    // Modules that are off by default count as inactive without a row too (e.g. a restored dump from before them).
    for id in DEFAULT_INACTIVE {
        if !rows.iter().any(|(row, _)| row == id) {
            inactive.insert((*id).to_string());
        }
    }
    Ok(inactive)
}

async fn status_list(pool: &sqlx::PgPool) -> ApiResult<Vec<Value>> {
    let inactive = inactive_ids(pool).await?;
    Ok(MANIFESTS
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "name": name_json(m),
                "version": m.version,
                "active": !inactive.contains(m.id),
                "requires": m.requires,
                "optional": m.optional,
            })
        })
        .collect())
}

/// Navigation entries of a module manifest (Nest `ModuleManifest.navigation`), generated by
/// `rust/tools/export-navigation.mts` from the contracts.
fn navigation_of(module_id: &str) -> Value {
    static NAVIGATION: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    NAVIGATION
        .get_or_init(|| serde_json::from_str(include_str!("module_navigation.json")).unwrap_or(Value::Null))
        .get(module_id)
        .cloned()
        .unwrap_or_else(|| json!([]))
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/modules", get(active_modules))
        .route("/api/core/modules/kiosk/{path}", get(kiosk))
        .route("/api/core/modules/status", get(status))
        .route("/api/core/modules/{id}", put(set_active))
        .with_state(auth)
}

async fn active_modules(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let _user = require_user(&auth, &jar, &headers).await?;
    let inactive = inactive_ids(&auth.db.pool).await?;
    let items: Vec<Value> = MANIFESTS
        .iter()
        .filter(|m| !inactive.contains(m.id))
        .map(|m| {
            let mut item = json!({
                "id": m.id,
                "name": name_json(m),
                "version": m.version,
                "navigation": navigation_of(m.id),
            });
            if let (Some(remote), Some(exposed)) = (m.remote, m.exposed) {
                item["frontend"] = json!({
                    "remote": remote,
                    "exposed": exposed,
                    "entry": frontend_entry(m.id),
                });
            }
            item
        })
        .collect();
    Ok(Json(Value::Array(items)))
}

async fn kiosk(State(auth): State<AuthState>, Path(path): Path<String>) -> ApiResult<Json<Value>> {
    let module = MANIFESTS
        .iter()
        .find(|m| m.kiosk_path == Some(path.as_str()))
        .ok_or_else(ForgaError::not_found)?;
    let (Some(remote), Some(exposed)) = (module.remote, module.kiosk_exposed) else {
        return Err(ForgaError::not_found());
    };
    let inactive = inactive_ids(&auth.db.pool).await?;
    if inactive.contains(module.id) {
        return Err(ForgaError::new(axum::http::StatusCode::NOT_FOUND, "modules.inactive")
            .with_params(json!({ "module": module.id })));
    }
    Ok(Json(json!({
        "moduleId": module.id,
        "remote": remote,
        "exposed": exposed,
        "entry": frontend_entry(module.id),
    })))
}

async fn status(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, MODULES_MANAGE).await?;
    Ok(Json(Value::Array(status_list(&auth.db.pool).await?)))
}

#[derive(Debug, Deserialize)]
struct Activation {
    active: bool,
}

async fn set_active(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Activation>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, MODULES_MANAGE).await?;
    let module = MANIFESTS
        .iter()
        .find(|m| m.id == id)
        .ok_or_else(ForgaError::not_found)?;
    let mut inactive = inactive_ids(&auth.db.pool).await?;

    if body.active {
        let missing: Vec<&str> = module
            .requires
            .iter()
            .copied()
            .filter(|r| inactive.contains(*r))
            .collect();
        if !missing.is_empty() {
            return Err(ForgaError::bad_request("modules.requirementsInactive")
                .with_params(json!({ "modules": missing })));
        }
        inactive.remove(module.id);
    } else {
        let dependents: Vec<&str> = MANIFESTS
            .iter()
            .filter(|m| !inactive.contains(m.id) && m.requires.contains(&module.id))
            .map(|m| m.id)
            .collect();
        if !dependents.is_empty() {
            return Err(ForgaError::bad_request("modules.requiredByActive")
                .with_params(json!({ "modules": dependents })));
        }
        inactive.insert(module.id.to_string());
    }

    sqlx::query(
        r#"insert into core.module (id, active, updated_at)
           values ($1, $2, now())
           on conflict (id) do update set active = excluded.active, updated_at = excluded.updated_at"#,
    )
    .bind(module.id)
    .bind(body.active)
    .execute(&auth.db.pool)
    .await?;

    // Ensure rows exist for installed modules that still have no state (Nest upsert).
    for m in MANIFESTS {
        let _ = sqlx::query(
            r#"insert into core.module (id, active, updated_at) values ($1, $2, now())
               on conflict (id) do nothing"#,
        )
        .bind(m.id)
        .bind(default_active(m.id))
        .execute(&auth.db.pool)
        .await;
    }

    auth.audit(
        if body.active {
            "modules.activated"
        } else {
            "modules.deactivated"
        },
        json!({ "moduleId": id }),
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok(Json(Value::Array(status_list(&auth.db.pool).await?)))
}

/// Helper for onboarding / privacy: inactive module ids.
pub async fn load_inactive(pool: &sqlx::PgPool) -> HashSet<String> {
    inactive_ids(pool).await.unwrap_or_default()
}

/// First `/api/<segment>/…` path segment, lowercased and URI-decoded (Nest `ModuleGateMiddleware`).
pub fn api_module_segment(path: &str) -> Option<String> {
    let rest = path.strip_prefix('/')?;
    let mut parts = rest.split('/');
    let api = parts.next()?;
    if !api.eq_ignore_ascii_case("api") {
        return None;
    }
    let raw = parts.next()?.split(['?', '#']).next()?.trim();
    if raw.is_empty() {
        return None;
    }
    let decoded = percent_decode(raw).unwrap_or_else(|| raw.to_string());
    Some(decoded.to_ascii_lowercase())
}

fn percent_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let h = hex_nibble(bytes[i + 1])?;
                let l = hex_nibble(bytes[i + 2])?;
                out.push((h << 4) | l);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Nest `ModuleGateMiddleware`: `404 { code: "modules.inactive", module }` for inactive module routes.
pub async fn module_gate_middleware(
    State(auth): State<AuthState>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    if let Some(segment) = api_module_segment(&path) {
        match inactive_ids(&auth.db.pool).await {
            Ok(inactive) if inactive.contains(&segment) => {
                return ForgaError::new(StatusCode::NOT_FOUND, "modules.inactive")
                    .with_params(json!({ "module": segment }))
                    .into_response();
            }
            Err(error) => return error.into_response(),
            _ => {}
        }
    }
    next.run(req).await
}

#[cfg(test)]
mod manifest_tests {
    use super::MANIFESTS;
    use std::collections::HashSet;

    /// Nest `sortModules` checks the installed modules at startup; the Rust table is static, so the same rules hold
    /// as an invariant of the table.
    #[test]
    fn requirements_are_installed_ids_are_unique_and_the_order_has_no_cycle() {
        let ids: Vec<&str> = MANIFESTS.iter().map(|m| m.id).collect();
        let unique: HashSet<&str> = ids.iter().copied().collect();
        assert_eq!(unique.len(), ids.len(), "module ids are unique");
        assert!(!unique.contains("core"), "core is reserved");
        for module in MANIFESTS {
            assert!(
                module.id.chars().next().is_some_and(|c| c.is_ascii_lowercase()) && module.id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "{} is a valid module id",
                module.id
            );
            for required in module.requires {
                assert!(unique.contains(required), "{} requires {required}, which is not installed", module.id);
            }
        }
        // Loading order: every module after its requirements (Kahn's algorithm; leftovers would be a cycle).
        let mut loaded: HashSet<&str> = HashSet::new();
        while loaded.len() < MANIFESTS.len() {
            let ready: Vec<&str> = MANIFESTS.iter().filter(|m| !loaded.contains(m.id) && m.requires.iter().all(|r| loaded.contains(r))).map(|m| m.id).collect();
            assert!(!ready.is_empty(), "cyclic module requirements");
            loaded.extend(ready);
        }
    }
}

#[cfg(test)]
mod gate_tests {
    use serde_json::Value;

    use super::{
        api_module_segment, module_onboarding_label, module_onboarding_settings_keys,
        module_settings_in_onboarding,
    };

    #[test]
    fn extracts_and_normalizes_module_segment() {
        assert_eq!(
            api_module_segment("/api/Cost-Recovery/notices"),
            Some("cost-recovery".into())
        );
        assert_eq!(
            api_module_segment("/api/incidents/reports/1"),
            Some("incidents".into())
        );
        assert_eq!(api_module_segment("/api/core/modules"), Some("core".into()));
        assert_eq!(api_module_segment("/health"), None);
        assert_eq!(
            api_module_segment("/api/info-terminal/kiosk/session"),
            Some("info-terminal".into())
        );
        assert_eq!(
            api_module_segment("/api/Cost%2DRecovery/x"),
            Some("cost-recovery".into())
        );
    }

    #[test]
    fn onboarding_module_steps_match_nest_nav_and_settings_map() {
        assert!(module_settings_in_onboarding("incidents"));
        assert!(module_settings_in_onboarding("info-terminal"));
        assert!(!module_settings_in_onboarding("privacy"));
        assert!(!module_settings_in_onboarding("mp-feuer"));
        assert!(!module_settings_in_onboarding("clothing"));
        assert!(!module_settings_in_onboarding("promotions"));
        assert!(!module_settings_in_onboarding("backup"));
        assert!(!module_settings_in_onboarding("personal"));
        assert_eq!(
            module_onboarding_settings_keys("masterdata"),
            Some(
                &[
                    "masterdata.membership",
                    "masterdata.certificates",
                    "masterdata.driverLicense",
                    "masterdata.personFields",
                ][..]
            )
        );
        assert_eq!(
            module_onboarding_settings_keys("equipment"),
            Some(&["equipment.settings"][..])
        );
        assert_eq!(
            module_onboarding_label("masterdata")
                .and_then(|v| v.get("de").and_then(Value::as_str).map(str::to_string)),
            Some("Feuerwehrsatzung".into())
        );
    }
}

/// Installed module ids (for export / onboarding).
pub fn installed_ids() -> Vec<&'static str> {
    MANIFESTS.iter().map(|m| m.id).collect()
}

/// Whether a settings section belongs to an installed module with a settings page.
pub fn module_has_settings_section(module_id: &str) -> bool {
    matches!(
        module_id,
        "masterdata"
            | "incidents"
            | "training"
            | "respiratory-protection"
            | "compensation"
            | "equipment"
            | "cost-recovery"
            | "promotions"
            | "clothing"
            | "duty-officer"
            | "info-terminal"
            | "mp-feuer"
            | "backup"
            | "privacy"
            | "personal"
    )
}

/// Nest onboarding `module:*` steps: non-empty settings map **and** nav
/// `section === 'settings' && path === 'settings' && onboarding !== false`.
///
/// Skipped vs Nest:
/// - `privacy` / `mp-feuer`: `onboarding: false` (privacy uses dedicated provider steps)
/// - `clothing`: settings nav path is `articles`
/// - `promotions`: settings nav path is `rules`
/// - `backup`: empty module `settings` map (`settingsAccess` only)
/// - `personal`: no settings map / no settings nav page
pub fn module_settings_in_onboarding(module_id: &str) -> bool {
    module_onboarding_meta(module_id).is_some()
}

/// Nest settings-nav `label` (`section === 'settings' && path === 'settings'`).
pub fn module_onboarding_label(module_id: &str) -> Option<Value> {
    module_onboarding_meta(module_id).map(|m| json!({ "de": m.label_de, "en": m.label_en }))
}

/// Exact Nest module `settings` map keys for `done` (prefer over `{id}.` prefix).
pub fn module_onboarding_settings_keys(module_id: &str) -> Option<&'static [&'static str]> {
    module_onboarding_meta(module_id).map(|m| m.settings_keys)
}

struct OnboardingMeta {
    label_de: &'static str,
    label_en: &'static str,
    settings_keys: &'static [&'static str],
}

/// Nest parity: settings-nav label + module settings-map keys for onboarding `module:*`.
fn module_onboarding_meta(module_id: &str) -> Option<OnboardingMeta> {
    Some(match module_id {
        "masterdata" => OnboardingMeta {
            label_de: "Feuerwehrsatzung",
            label_en: "Fire brigade statute",
            settings_keys: &[
                "masterdata.membership",
                "masterdata.certificates",
                "masterdata.driverLicense",
                "masterdata.personFields",
            ],
        },
        "incidents" => OnboardingMeta {
            label_de: "Einsatzberichte",
            label_en: "Incident reports",
            settings_keys: &["incidents.general"],
        },
        "training" => OnboardingMeta {
            label_de: "Dienste",
            label_en: "Services",
            settings_keys: &["training.general"],
        },
        "respiratory-protection" => OnboardingMeta {
            label_de: "Atemschutz",
            label_en: "Respiratory protection",
            settings_keys: &["respiratory-protection.rule"],
        },
        "compensation" => OnboardingMeta {
            label_de: "Entschädigungen",
            label_en: "Compensation",
            settings_keys: &["compensation.general"],
        },
        "equipment" => OnboardingMeta {
            label_de: "Geräte",
            label_en: "Equipment",
            settings_keys: &["equipment.settings"],
        },
        "cost-recovery" => OnboardingMeta {
            label_de: "Kostenersatz",
            label_en: "Cost recovery",
            settings_keys: &["cost-recovery.general"],
        },
        "duty-officer" => OnboardingMeta {
            label_de: "Einsatzleiter vom Dienst",
            label_en: "Duty officer",
            settings_keys: &["duty-officer.general"],
        },
        "info-terminal" => OnboardingMeta {
            label_de: "Infoterminal",
            label_en: "Info terminal",
            settings_keys: &["info-terminal.general"],
        },
        _ => return None,
    })
}
