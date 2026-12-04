//! Nest `AccessLog` (`libs/core/core-api/.../privacy/access-log.ts`): modules record reads of
//! especially protected data. The privacy module stores rows; while it is inactive (or missing)
//! nothing is written. Recording never fails the request that read the data.

use std::collections::{BTreeMap, HashSet};
use std::sync::{OnceLock, RwLock};

use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::AuthedUser;
use crate::modules_api;
use crate::validate::berlin_today;

/// Area used by `GET /api/core/export…` (Nest `CORE_AREAS['core.export']`).
pub const CORE_EXPORT_AREA: &str = "core.export";

fn area_registry() -> &'static RwLock<BTreeMap<&'static str, (&'static str, &'static str)>> {
    static AREAS: OnceLock<RwLock<BTreeMap<&'static str, (&'static str, &'static str)>>> = OnceLock::new();
    AREAS.get_or_init(|| {
        let mut map = BTreeMap::new();
        map.insert(
            CORE_EXPORT_AREA,
            (
                "Vollexport bzw. Auskunft als JSON",
                "Full export or access as JSON",
            ),
        );
        RwLock::new(map)
    })
}

/// Nest `AccessLog.registerArea`: name of a read-log area for filters and `areaLabel`.
pub fn register_area(key: &'static str, de: &'static str, en: &'static str) {
    if let Ok(mut map) = area_registry().write() {
        map.insert(key, (de, en));
    }
}

/// Nest `AccessLog.areaLabel`: registered label, or the raw key for both languages.
pub fn area_label(key: &str) -> Value {
    if let Ok(map) = area_registry().read() {
        if let Some((de, en)) = map.get(key) {
            return json!({ "de": *de, "en": *en });
        }
    }
    json!({ "de": key, "en": key })
}

/// Nest `AccessLog.areaKeys`: all registered area keys (including those without log rows yet).
pub fn area_keys() -> Vec<String> {
    area_registry()
        .read()
        .map(|map| map.keys().map(|k| (*k).to_string()).collect())
        .unwrap_or_default()
}

/// Nest `AccessLog.record`: one row per user, person, area and day, counted up.
///
/// - `person_ids` entries: `Some(uuid)` for a person, `None` for all persons at once (full module export → `person_key` `*`).
/// - Own person data is not logged unless an administrator is impersonating (then the admin is the reader).
/// - Failures are logged and swallowed.
pub async fn record(pool: &PgPool, user: &AuthedUser, person_ids: &[Option<&str>], area: &str) {
    if modules_api::load_inactive(pool).await.contains("privacy") {
        return;
    }
    let reader = user.factor_owner().to_string();
    let own = user.person_id.as_deref();
    let impersonating = user.impersonator.is_some();
    let mut seen = HashSet::new();
    let mut targets: Vec<Option<String>> = Vec::new();
    for id in person_ids {
        match id {
            None => {
                if seen.insert(None) {
                    targets.push(None);
                }
            }
            Some(id) => {
                if !is_uuid(id) {
                    continue;
                }
                if !impersonating && Some(*id) == own {
                    continue;
                }
                if seen.insert(Some(id.to_string())) {
                    targets.push(Some(id.to_string()));
                }
            }
        }
    }
    if targets.is_empty() {
        return;
    }
    let day = berlin_today();
    for person_id in targets {
        let person_key = person_id.as_deref().unwrap_or("*");
        let result = sqlx::query(
            r#"insert into privacy.access_log (id, user_id, person_id, person_key, area, day, count, first_at, last_at)
               values ($1, $2, $3, $4, $5, $6, 1, now(), now())
               on conflict (user_id, person_key, area, day)
               do update set count = privacy.access_log.count + 1, last_at = excluded.last_at"#,
        )
        .bind(Uuid::now_v7())
        .bind(&reader)
        .bind(person_id.as_deref())
        .bind(person_key)
        .bind(area)
        .bind(&day)
        .execute(pool)
        .await;
        if let Err(error) = result {
            tracing::error!(?error, "recording the read log failed");
        }
    }
}

fn is_uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_check() {
        assert!(is_uuid("019a8f3e-5c2b-7d11-8a90-abcdef012345"));
        assert!(!is_uuid("not-a-uuid"));
        assert!(!is_uuid("*"));
    }

    #[test]
    fn core_export_area_is_registered() {
        let label = area_label(CORE_EXPORT_AREA);
        assert_eq!(label["de"], "Vollexport bzw. Auskunft als JSON");
        assert_eq!(label["en"], "Full export or access as JSON");
        assert!(area_keys().iter().any(|k| k == CORE_EXPORT_AREA));
        let unknown = area_label("unknown.area");
        assert_eq!(unknown["de"], "unknown.area");
        assert_eq!(unknown["en"], "unknown.area");
    }
}
