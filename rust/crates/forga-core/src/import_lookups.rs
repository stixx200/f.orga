//! Import lookup targets for `assertMappings`, mapping-list descriptions and lookups HTTP (Nest `ImportRegistry`).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::auth::AuthedUser;
use crate::error::{ApiResult, ForgaError};
use crate::history::{self, HistoryActor};
use crate::import_normalize::mapping_normalized;
use crate::import_run::UsedMapping;
use crate::validate::{check_key, invalid};

/// State of a remembered mapping's target (Nest `ImportMappingTargetState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingTargetState {
    Active,
    Inactive,
    Deleted,
}

impl MappingTargetState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Inactive => "inactive",
            Self::Deleted => "deleted",
        }
    }
}

/// Name and state of a mapping target (Nest `MappingTarget`).
#[derive(Debug, Clone)]
pub struct MappingTarget {
    pub name: Option<Value>,
    pub state: MappingTargetState,
}

/// Localized name of a registered lookup kind, or `None` if nobody offers it.
pub fn kind_name(kind: &str) -> Option<Value> {
    Some(match kind {
        "qualification" => json!({ "de": "Lehrgänge und Qualifikationen", "en": "Courses and qualifications" }),
        "rank" => json!({ "de": "Dienstgrade", "en": "Ranks" }),
        "honor" => json!({ "de": "Ehrungen", "en": "Honors" }),
        "office" => json!({ "de": "Ämter", "en": "Offices" }),
        "exit-reason" => json!({ "de": "Austrittsgründe", "en": "Exit reasons" }),
        "function" => json!({ "de": "Funktionen im Einsatz", "en": "Incident functions" }),
        "department" => json!({ "de": "Abteilungen", "en": "Departments" }),
        "vehicle" => json!({ "de": "Fahrzeuge", "en": "Vehicles" }),
        "alarm-keyword" => json!({ "de": "Alarmstichworte", "en": "Alarm keywords" }),
        "session-type" => json!({ "de": "Diensttypen", "en": "Session types" }),
        "clothing-article" => json!({ "de": "Artikel der Kleiderkammer", "en": "Clothing articles" }),
        "equipment-category" => json!({ "de": "Kategorien", "en": "Categories" }),
        "equipment-type" => json!({ "de": "Gerätetypen", "en": "Equipment types" }),
        _ => return None,
    })
}

fn function_extra_name(key: &str) -> Option<Value> {
    Some(match key {
        "incidents:during-working-hours" => json!({
            "de": "Keine Funktion – Einsatz während der Arbeitszeit beim Dienstherrn",
            "en": "No function – assignment during working hours for the employer",
        }),
        "incidents:loss-of-earnings" => json!({
            "de": "Keine Funktion – Verdienstausfall",
            "en": "No function – loss of earnings",
        }),
        "incidents:ignore" => json!({
            "de": "Keine Funktion (ignorieren)",
            "en": "No function (ignore)",
        }),
        _ => return None,
    })
}

fn localized(name: &Value) -> Value {
    json!({
        "de": name.get("de").and_then(|v| v.as_str()).unwrap_or(""),
        "en": name.get("en").and_then(|v| v.as_str()).unwrap_or(""),
    })
}

/// Active keys (and names) a lookup offers, including extras; `None` if the kind is unknown.
async fn active_targets(pool: &PgPool, kind: &str) -> ApiResult<Option<HashMap<String, Value>>> {
    Ok(Some(match kind {
        "qualification" | "rank" | "honor" | "office" | "exit-reason" | "function" => {
            let mut map = catalog_targets(pool, kind, true).await?;
            if matches!(kind, "qualification" | "honor" | "office") {
                for (key, name) in course_targets(pool, true).await? {
                    map.insert(key, name);
                }
            }
            if kind == "function" {
                for key in ["incidents:during-working-hours", "incidents:loss-of-earnings", "incidents:ignore"] {
                    if let Some(name) = function_extra_name(key) {
                        map.insert(key.to_string(), name);
                    }
                }
            }
            map
        }
        "department" => department_targets(pool).await?,
        "vehicle" => vehicle_targets(pool).await?,
        "alarm-keyword" => {
            let rows = sqlx::query(r#"select key, name from incidents.alarm_keyword where active order by key"#)
                .fetch_all(pool)
                .await?;
            rows.into_iter()
                .map(|r| (r.get::<String, _>("key"), localized(&r.get("name"))))
                .collect()
        }
        "session-type" => {
            let rows = sqlx::query(r#"select key, name from training.session_type where active order by sort_order, key"#)
                .fetch_all(pool)
                .await?;
            rows.into_iter()
                .map(|r| (r.get::<String, _>("key"), localized(&r.get("name"))))
                .collect()
        }
        "clothing-article" => {
            let rows = sqlx::query(r#"select key, name from clothing.article where active order by sort_order"#)
                .fetch_all(pool)
                .await?;
            rows.into_iter()
                .map(|r| (r.get::<String, _>("key"), localized(&r.get("name"))))
                .collect()
        }
        "equipment-category" => {
            let rows = sqlx::query(r#"select key, name from equipment.category order by key"#)
                .fetch_all(pool)
                .await?;
            rows.into_iter()
                .map(|r| (r.get::<String, _>("key"), localized(&r.get("name"))))
                .collect()
        }
        "equipment-type" => equipment_type_targets(pool).await?,
        _ => return Ok(None),
    }))
}

/// All keys (active and inactive) for describe; falls back to active when the lookup has no inactive set.
async fn all_targets(pool: &PgPool, kind: &str) -> ApiResult<Option<HashMap<String, Value>>> {
    Ok(Some(match kind {
        "qualification" | "rank" | "honor" | "office" | "exit-reason" | "function" => {
            let mut map = catalog_targets(pool, kind, false).await?;
            if matches!(kind, "qualification" | "honor" | "office") {
                for (key, name) in course_targets(pool, false).await? {
                    map.insert(key, name);
                }
            }
            if kind == "function" {
                for key in ["incidents:during-working-hours", "incidents:loss-of-earnings", "incidents:ignore"] {
                    if let Some(name) = function_extra_name(key) {
                        map.insert(key.to_string(), name);
                    }
                }
            }
            map
        }
        "alarm-keyword" => {
            let rows = sqlx::query(r#"select key, name from incidents.alarm_keyword order by key"#)
                .fetch_all(pool)
                .await?;
            rows.into_iter()
                .map(|r| (r.get::<String, _>("key"), localized(&r.get("name"))))
                .collect()
        }
        "session-type" => {
            let rows = sqlx::query(r#"select key, name from training.session_type order by sort_order, key"#)
                .fetch_all(pool)
                .await?;
            rows.into_iter()
                .map(|r| (r.get::<String, _>("key"), localized(&r.get("name"))))
                .collect()
        }
        "clothing-article" => {
            let rows = sqlx::query(r#"select key, name from clothing.article order by sort_order"#)
                .fetch_all(pool)
                .await?;
            rows.into_iter()
                .map(|r| (r.get::<String, _>("key"), localized(&r.get("name"))))
                .collect()
        }
        // Departments, vehicles, equipment have no inactive set in Nest.
        "department" | "vehicle" | "equipment-category" | "equipment-type" => {
            return active_targets(pool, kind).await;
        }
        _ => return Ok(None),
    }))
}

async fn catalog_targets(pool: &PgPool, kind: &str, active_only: bool) -> ApiResult<HashMap<String, Value>> {
    let sql = if active_only {
        r#"select key, name from masterdata.catalog_entry where kind = $1 and active order by sort_order, key"#
    } else {
        r#"select key, name from masterdata.catalog_entry where kind = $1 order by sort_order, key"#
    };
    let rows = sqlx::query(sql).bind(kind).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get::<String, _>("key"), localized(&r.get("name"))))
        .collect())
}

async fn course_targets(pool: &PgPool, active_only: bool) -> ApiResult<Vec<(String, Value)>> {
    let sql = if active_only {
        r#"select key, name from masterdata.course where active order by sort_order, key"#
    } else {
        r#"select key, name from masterdata.course order by sort_order, key"#
    };
    let rows = sqlx::query(sql).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let key: String = r.get("key");
            let name: Value = r.get("name");
            let de = name.get("de").and_then(|v| v.as_str()).unwrap_or("");
            let en = name.get("en").and_then(|v| v.as_str()).unwrap_or("");
            (
                format!("course:{key}"),
                json!({
                    "de": format!("{de} (Lehrgangsteilnahme)"),
                    "en": format!("{en} (course attendance)"),
                }),
            )
        })
        .collect())
}

async fn department_targets(pool: &PgPool) -> ApiResult<HashMap<String, Value>> {
    let rows = sqlx::query(r#"select id::text as id, name, short_name from masterdata.department order by name"#)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let id: String = r.get("id");
            let name: String = r.get("name");
            let short: String = r.get("short_name");
            let label = if !short.is_empty() && short != name {
                format!("{name} ({short})")
            } else {
                name
            };
            (id, json!({ "de": label.clone(), "en": label }))
        })
        .collect())
}

async fn vehicle_targets(pool: &PgPool) -> ApiResult<HashMap<String, Value>> {
    let rows = sqlx::query(
        r#"select id::text as id, designation, radio_call_sign from masterdata.vehicle order by designation"#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let id: String = r.get("id");
            let designation: String = r.get("designation");
            let call: String = r.get("radio_call_sign");
            let label = if call.is_empty() {
                designation
            } else {
                format!("{designation} · {call}")
            };
            (id, json!({ "de": label.clone(), "en": label }))
        })
        .collect())
}

async fn equipment_type_targets(pool: &PgPool) -> ApiResult<HashMap<String, Value>> {
    let categories: HashMap<String, (Value, Option<String>)> = sqlx::query(r#"select key, name, parent_key from equipment.category"#)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|r| (r.get("key"), (r.get("name"), r.get("parent_key"))))
        .collect();
    let category_path = |key: &str, lang: &str| -> String {
        let mut names = Vec::new();
        let mut seen = HashSet::new();
        let mut current = Some(key.to_string());
        while let Some(k) = current {
            if !seen.insert(k.clone()) {
                break;
            }
            match categories.get(&k) {
                Some((name, parent)) => {
                    names.push(name.get(lang).and_then(|v| v.as_str()).unwrap_or("").to_string());
                    current = parent.clone();
                }
                None => break,
            }
        }
        names.reverse();
        names.join(" › ")
    };
    let rows = sqlx::query(r#"select key, name, category_key from equipment.equipment_type order by key"#)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let key: String = r.get("key");
            let name: Value = r.get("name");
            let category_key: String = r.get("category_key");
            let de_name = name.get("de").and_then(|v| v.as_str()).unwrap_or("");
            let en_name = name.get("en").and_then(|v| v.as_str()).unwrap_or("");
            let de_path = category_path(&category_key, "de");
            let en_path = category_path(&category_key, "en");
            (
                key,
                json!({
                    "de": if de_path.is_empty() { de_name.to_string() } else { format!("{de_name} ({de_path})") },
                    "en": if en_path.is_empty() { en_name.to_string() } else { format!("{en_name} ({en_path})") },
                }),
            )
        })
        .collect())
}

/// Throws `imports.unknownLookup` or `imports.unknownMappingTarget` unless every mapping points to an active target.
pub async fn assert_mappings(pool: &PgPool, mappings: &Value) -> ApiResult<()> {
    let Some(by_kind) = mappings.as_object() else {
        return Ok(());
    };
    for (kind, values) in by_kind {
        let targets = active_targets(pool, kind).await?;
        check_kind_mappings(kind, values, targets.as_ref())?;
    }
    Ok(())
}

/// One lookup of `assert_mappings`: `targets` are its active keys, `None` if no lookup of that kind exists.
fn check_kind_mappings(kind: &str, values: &Value, targets: Option<&HashMap<String, Value>>) -> ApiResult<()> {
    let Some(targets) = targets else {
        return Err(ForgaError::bad_request("imports.unknownLookup").with_params(json!({ "kind": kind })));
    };
    let Some(values) = values.as_object() else { return Ok(()) };
    for (value, key) in values {
        let Some(key) = key.as_str() else { continue };
        if !targets.contains_key(key) {
            return Err(ForgaError::bad_request("imports.unknownMappingTarget").with_params(json!({
                "kind": kind,
                "value": value,
                "key": key,
            })));
        }
    }
    Ok(())
}

/// Active, inactive (still there, switched off) or deleted (gone) target `key` of a lookup.
fn classify_target(key: &str, active: &HashMap<String, Value>, all: &HashMap<String, Value>) -> MappingTarget {
    if let Some(name) = active.get(key) {
        MappingTarget { name: Some(name.clone()), state: MappingTargetState::Active }
    } else if let Some(name) = all.get(key) {
        MappingTarget { name: Some(name.clone()), state: MappingTargetState::Inactive }
    } else {
        MappingTarget { name: None, state: MappingTargetState::Deleted }
    }
}

/// State of the targets `keys` of the lookup `kind` (Nest `describeTargets`).
pub async fn describe_targets(pool: &PgPool, kind: &str, keys: &[String]) -> ApiResult<HashMap<String, MappingTarget>> {
    let active = active_targets(pool, kind).await?.unwrap_or_default();
    let all = all_targets(pool, kind).await?.unwrap_or_default();
    Ok(keys.iter().map(|key| (key.clone(), classify_target(key, &active, &all))).collect())
}

/// Active remembered mappings for a run (`MappingStore.remembered`): kind → normalized → key.
pub async fn active_remembered(
    pool: &PgPool,
    table: &str,
) -> ApiResult<HashMap<String, HashMap<String, String>>> {
    let sql = format!("select kind, normalized, key from {table}");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).fetch_all(pool).await?;
    let mut by_kind: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for r in rows {
        by_kind
            .entry(r.get("kind"))
            .or_default()
            .push((r.get("normalized"), r.get("key")));
    }
    let mut out: HashMap<String, HashMap<String, String>> = HashMap::new();
    for (kind, entries) in by_kind {
        let keys: Vec<String> = entries.iter().map(|(_, k)| k.clone()).collect();
        let targets = describe_targets(pool, &kind, &keys).await?;
        let mut values = HashMap::new();
        for (normalized, key) in entries {
            if targets.get(&key).is_some_and(|t| t.state == MappingTargetState::Active) {
                values.insert(normalized, key);
            }
        }
        if !values.is_empty() {
            out.insert(kind, values);
        }
    }
    Ok(out)
}

const CORE_MAPPING: &str = "core.import_mapping";

/// Permissions of Nest import profiles (`ImportProfile.permission`) for `available(user)`.
const PROFILE_PERMISSIONS: &[&str] = &[
    "masterdata.persons.write",
    "incidents.reports.release",
    "training.plan",
    "respiratory-protection.examinations",
    "respiratory-protection.evidence",
    "equipment.write",
    "clothing.manage",
    "duty-officer.roster.manage",
    "cost-recovery.write",
];

/// Nest `ImportProfile.permission` by profile id.
pub fn profile_permission(id: &str) -> Option<&'static str> {
    Some(match id {
        "masterdata.persons" | "masterdata.career" => "masterdata.persons.write",
        "incidents.personnel" => "incidents.reports.release",
        "training.sessions" => "training.plan",
        "respiratory-protection.examinations" => "respiratory-protection.examinations",
        "respiratory-protection.stress-exercises" => "respiratory-protection.evidence",
        "equipment.inventory" => "equipment.write",
        "clothing.inventory" => "clothing.manage",
        "duty-officer.roster" => "duty-officer.roster.manage",
        "cost-recovery.payments" => "cost-recovery.write",
        _ => return None,
    })
}

/// Nest `AuthenticatedUser.holds`.
pub fn holds(user: &AuthedUser, permission: &str) -> bool {
    user.permissions.contains_key(permission) || user.locked_permissions.contains_key(permission)
}

/// Whether the user may use any import profile (Nest `registry.available(user).length > 0`).
pub fn has_import_profile(user: &AuthedUser) -> bool {
    PROFILE_PERMISSIONS.iter().any(|p| holds(user, p))
}

/// Nest `ImportRegistry.available(user)`: profiles the user holds, with `lockedInTestStage` for the stage.
pub fn available_profiles(catalog: &Value, user: &AuthedUser, test_stage: bool) -> Vec<Value> {
    let Some(arr) = catalog.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|profile| {
            let id = profile.get("id")?.as_str()?;
            let permission = profile_permission(id)?;
            if !holds(user, permission) {
                return None;
            }
            // JSON marks person-data profiles with `lockedInTestStage: true` as a static snapshot; Nest sets it
            // from `personData && isTestStage()` at runtime.
            let person_data = profile
                .get("lockedInTestStage")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut out = profile.clone();
            if let Some(obj) = out.as_object_mut() {
                obj.insert("lockedInTestStage".into(), json!(person_data && test_stage));
            }
            Some(out)
        })
        .collect()
}

struct LookupMeta {
    kind: &'static str,
    key_format: &'static str,
    create_permission: Option<&'static str>,
    create_category_kind: Option<&'static str>,
}

const LOOKUPS: &[LookupMeta] = &[
    LookupMeta {
        kind: "qualification",
        key_format: "slug",
        create_permission: Some("masterdata.catalogs.manage"),
        create_category_kind: None,
    },
    LookupMeta {
        kind: "rank",
        key_format: "slug",
        create_permission: Some("masterdata.catalogs.manage"),
        create_category_kind: None,
    },
    LookupMeta {
        kind: "honor",
        key_format: "slug",
        create_permission: Some("masterdata.catalogs.manage"),
        create_category_kind: None,
    },
    LookupMeta {
        kind: "office",
        key_format: "slug",
        create_permission: Some("masterdata.catalogs.manage"),
        create_category_kind: None,
    },
    LookupMeta {
        kind: "exit-reason",
        key_format: "slug",
        create_permission: Some("masterdata.catalogs.manage"),
        create_category_kind: None,
    },
    LookupMeta {
        kind: "function",
        key_format: "slug",
        create_permission: Some("masterdata.catalogs.manage"),
        create_category_kind: None,
    },
    LookupMeta {
        kind: "vehicle",
        key_format: "slug",
        create_permission: None,
        create_category_kind: None,
    },
    LookupMeta {
        kind: "department",
        key_format: "slug",
        create_permission: None,
        create_category_kind: None,
    },
    LookupMeta {
        kind: "alarm-keyword",
        key_format: "text",
        create_permission: Some("incidents.settings.manage"),
        create_category_kind: None,
    },
    LookupMeta {
        kind: "session-type",
        key_format: "slug",
        create_permission: Some("training.settings.manage"),
        create_category_kind: None,
    },
    LookupMeta {
        kind: "equipment-category",
        key_format: "slug",
        create_permission: None,
        create_category_kind: None,
    },
    LookupMeta {
        kind: "equipment-type",
        key_format: "slug",
        create_permission: Some("equipment.settings.manage"),
        create_category_kind: Some("equipment-category"),
    },
    LookupMeta {
        kind: "clothing-article",
        key_format: "slug",
        create_permission: None,
        create_category_kind: None,
    },
];

fn lookup_meta(kind: &str) -> Option<&'static LookupMeta> {
    LOOKUPS.iter().find(|l| l.kind == kind)
}

/// Nest `ImportRegistry.lookups(user)`.
pub fn lookup_infos(user: &AuthedUser) -> Vec<Value> {
    LOOKUPS
        .iter()
        .filter_map(|l| {
            let name = kind_name(l.kind)?;
            Some(json!({
                "kind": l.kind,
                "name": name,
                "keyFormat": l.key_format,
                "creatable": l.create_permission.is_some_and(|p| user.permissions.contains_key(p)),
                "createCategoryKind": l.create_category_kind,
            }))
        })
        .collect()
}

/// Nest `ImportRegistry.entries(kind)`: active targets including extras, ordered.
pub async fn list_entries(pool: &PgPool, kind: &str) -> ApiResult<Option<Vec<Value>>> {
    if lookup_meta(kind).is_none() {
        return Ok(None);
    }
    Ok(Some(match kind {
        "qualification" | "rank" | "honor" | "office" | "exit-reason" | "function" => {
            let mut entries = catalog_entry_list(pool, kind, true).await?;
            if matches!(kind, "qualification" | "honor" | "office") {
                for (key, name) in course_targets(pool, true).await? {
                    entries.push(json!({ "key": key, "name": name }));
                }
            }
            if kind == "function" {
                for key in ["incidents:during-working-hours", "incidents:loss-of-earnings", "incidents:ignore"] {
                    if let Some(name) = function_extra_name(key) {
                        entries.push(json!({ "key": key, "name": name }));
                    }
                }
            }
            entries
        }
        "department" => {
            let rows = sqlx::query(r#"select id::text as id, name, short_name from masterdata.department order by name"#)
                .fetch_all(pool)
                .await?;
            rows.into_iter()
                .map(|r| {
                    let name: String = r.get("name");
                    let short: String = r.get("short_name");
                    let label = if !short.is_empty() && short != name {
                        format!("{name} ({short})")
                    } else {
                        name
                    };
                    json!({ "key": r.get::<String, _>("id"), "name": { "de": label.clone(), "en": label } })
                })
                .collect()
        }
        "vehicle" => {
            let rows = sqlx::query(
                r#"select id::text as id, designation, radio_call_sign from masterdata.vehicle order by designation"#,
            )
            .fetch_all(pool)
            .await?;
            rows.into_iter()
                .map(|r| {
                    let designation: String = r.get("designation");
                    let call: String = r.get("radio_call_sign");
                    let label = if call.is_empty() {
                        designation
                    } else {
                        format!("{designation} · {call}")
                    };
                    json!({ "key": r.get::<String, _>("id"), "name": { "de": label.clone(), "en": label } })
                })
                .collect()
        }
        "alarm-keyword" => {
            let rows = sqlx::query(r#"select key, name from incidents.alarm_keyword where active order by key"#)
                .fetch_all(pool)
                .await?;
            rows.into_iter()
                .map(|r| json!({ "key": r.get::<String, _>("key"), "name": localized(&r.get("name")) }))
                .collect()
        }
        "session-type" => {
            let rows =
                sqlx::query(r#"select key, name from training.session_type where active order by sort_order, key"#)
                    .fetch_all(pool)
                    .await?;
            rows.into_iter()
                .map(|r| json!({ "key": r.get::<String, _>("key"), "name": localized(&r.get("name")) }))
                .collect()
        }
        "clothing-article" => {
            let rows = sqlx::query(r#"select key, name from clothing.article where active order by sort_order"#)
                .fetch_all(pool)
                .await?;
            rows.into_iter()
                .map(|r| json!({ "key": r.get::<String, _>("key"), "name": localized(&r.get("name")) }))
                .collect()
        }
        "equipment-category" => {
            let rows = sqlx::query(r#"select key, name, parent_key from equipment.category order by key"#)
                .fetch_all(pool)
                .await?;
            rows.into_iter()
                .map(|r| {
                    json!({
                        "key": r.get::<String, _>("key"),
                        "name": localized(&r.get("name")),
                        "parentKey": r.get::<Option<String>, _>("parent_key"),
                    })
                })
                .collect()
        }
        "equipment-type" => {
            let map = equipment_type_targets(pool).await?;
            let mut keys: Vec<_> = map.keys().cloned().collect();
            keys.sort();
            keys.into_iter()
                .filter_map(|key| {
                    let name = map.get(&key)?.clone();
                    Some(json!({ "key": key, "name": name }))
                })
                .collect()
        }
        _ => return Ok(None),
    }))
}

async fn catalog_entry_list(pool: &PgPool, kind: &str, active_only: bool) -> ApiResult<Vec<Value>> {
    let sql = if active_only {
        r#"select key, name from masterdata.catalog_entry where kind = $1 and active order by sort_order, key"#
    } else {
        r#"select key, name from masterdata.catalog_entry where kind = $1 order by sort_order, key"#
    };
    let rows = sqlx::query(sql).bind(kind).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|r| json!({ "key": r.get::<String, _>("key"), "name": localized(&r.get("name")) }))
        .collect())
}

fn default_catalog_attributes(kind: &str) -> Value {
    match kind {
        "function" => json!({ "abbreviation": "" }),
        "qualification" => json!({ "validityMonths": Value::Null }),
        "rank" => json!({ "abbreviation": "", "level": 0 }),
        _ => json!({}),
    }
}

/// Nest `POST /api/core/imports/lookups/:kind` body after `ImportLookupEntryInput`.
pub struct CreateLookupInput {
    pub key: String,
    pub name: String,
    pub category_key: Option<String>,
}

/// Creates a lookup entry (Nest `lookup.create.run`); returns `{ key, name }`.
pub async fn create_lookup_entry(
    pool: &PgPool,
    user: &AuthedUser,
    kind: &str,
    input: CreateLookupInput,
) -> ApiResult<Value> {
    let meta = lookup_meta(kind).ok_or_else(|| {
        ForgaError::new(axum::http::StatusCode::NOT_FOUND, "imports.unknownLookup").with_params(json!({ "kind": kind }))
    })?;
    let Some(permission) = meta.create_permission else {
        return Err(denied(&[]));
    };
    if !user.permissions.contains_key(permission) {
        if user.locked_permissions.contains_key(permission) {
            return Err(ForgaError::new(axum::http::StatusCode::FORBIDDEN, "auth.stepUpRequired")
                .with_enrolled(user.mfa_enrolled));
        }
        return Err(denied(&[permission]));
    }

    let key = input.key.trim().to_string();
    let name_text = input.name.trim().to_string();
    if key.is_empty() || key.chars().count() > 60 {
        return Err(invalid("key", "Too small: expected string to have >=1 characters"));
    }
    if name_text.is_empty() || name_text.chars().count() > 200 {
        return Err(invalid("name", "Too small: expected string to have >=1 characters"));
    }
    let name = json!({ "de": name_text.clone(), "en": name_text });
    let actor = HistoryActor::from(user);
    let mut tx = pool.begin().await?;

    let entry = match kind {
        "qualification" | "rank" | "honor" | "office" | "exit-reason" | "function" => {
            check_key("key", &key)?;
            let taken: bool =
                sqlx::query_scalar(r#"select exists(select 1 from masterdata.catalog_entry where kind = $1 and key = $2)"#)
                    .bind(kind)
                    .bind(&key)
                    .fetch_one(&mut *tx)
                    .await?;
            if taken {
                return Err(ForgaError::conflict("catalog.keyTaken").with_params(json!({ "key": key })));
            }
            let last: Option<i32> = sqlx::query_scalar(
                r#"select sort_order from masterdata.catalog_entry where kind = $1 order by sort_order desc limit 1"#,
            )
            .bind(kind)
            .fetch_optional(&mut *tx)
            .await?;
            let sort_order = last.unwrap_or(0) + 10;
            let id = Uuid::now_v7();
            let attributes = default_catalog_attributes(kind);
            sqlx::query(
                r#"insert into masterdata.catalog_entry (id, kind, key, name, sort_order, active, attributes, version)
                   values ($1, $2, $3, $4, $5, true, $6, 1)"#,
            )
            .bind(id)
            .bind(kind)
            .bind(&key)
            .bind(&name)
            .bind(sort_order)
            .bind(&attributes)
            .execute(&mut *tx)
            .await?;
            history::record_created(&mut tx, &actor, "masterdata.catalog_entry", id, None, &[]).await?;
            json!({ "key": key, "name": name })
        }
        "session-type" => {
            check_key("key", &key)?;
            let taken: bool = sqlx::query_scalar(r#"select exists(select 1 from training.session_type where key = $1)"#)
                .bind(&key)
                .fetch_one(&mut *tx)
                .await?;
            if taken {
                return Err(ForgaError::conflict("catalog.keyTaken").with_params(json!({ "key": key })));
            }
            let last: Option<i32> =
                sqlx::query_scalar(r#"select sort_order from training.session_type order by sort_order desc limit 1"#)
                    .fetch_optional(&mut *tx)
                    .await?;
            let sort_order = last.unwrap_or(0) + 10;
            let id = Uuid::now_v7();
            sqlx::query(
                r#"insert into training.session_type
                   (id, key, name, category, counts_for_participation, compensation, record, active, sort_order)
                   values ($1, $2, $3, 'training', true, 'training', null, true, $4)"#,
            )
            .bind(id)
            .bind(&key)
            .bind(&name)
            .bind(sort_order)
            .execute(&mut *tx)
            .await?;
            history::record_created(&mut tx, &actor, "training.session_type", id, None, &[]).await?;
            json!({ "key": key, "name": name })
        }
        "alarm-keyword" => {
            if key.chars().count() > 40 {
                return Err(invalid("key", "Too big: expected string to have <=40 characters"));
            }
            let taken: bool = sqlx::query_scalar(r#"select exists(select 1 from incidents.alarm_keyword where key = $1)"#)
                .bind(&key)
                .fetch_one(&mut *tx)
                .await?;
            if taken {
                return Err(ForgaError::conflict("catalog.keyTaken").with_params(json!({ "key": key })));
            }
            let id = Uuid::now_v7();
            sqlx::query(
                r#"insert into incidents.alarm_keyword
                   (id, key, name, main_type, technical_category, false_alarm_type, requires_vehicle, compensation_kind, active, version)
                   values ($1, $2, $3, null, null, null, true, 'incident', true, 1)"#,
            )
            .bind(id)
            .bind(&key)
            .bind(&name)
            .execute(&mut *tx)
            .await?;
            history::record_created(&mut tx, &actor, "incidents.alarm_keyword", id, None, &[]).await?;
            json!({ "key": key, "name": name })
        }
        "equipment-type" => {
            check_key("key", &key)?;
            let category_key = input.category_key.unwrap_or_default();
            let cat_ok: bool = sqlx::query_scalar(r#"select exists(select 1 from equipment.category where key = $1)"#)
                .bind(&category_key)
                .fetch_one(&mut *tx)
                .await?;
            if !cat_ok {
                return Err(ForgaError::bad_request("equipment.unknownCategory").with_params(json!({ "key": category_key })));
            }
            let taken: bool = sqlx::query_scalar(r#"select exists(select 1 from equipment.equipment_type where key = $1)"#)
                .bind(&key)
                .fetch_one(&mut *tx)
                .await?;
            if taken {
                return Err(ForgaError::bad_request("equipment.keyTaken").with_params(json!({ "key": key })));
            }
            let id = Uuid::now_v7();
            sqlx::query(
                r#"insert into equipment.equipment_type
                   (id, key, name, category_key, manufacturer, model, inspection_keys, properties, version)
                   values ($1, $2, $3, $4, '', '', '[]'::jsonb, '[]'::jsonb, 1)"#,
            )
            .bind(id)
            .bind(&key)
            .bind(&name)
            .bind(&category_key)
            .execute(&mut *tx)
            .await?;
            history::record_created(&mut tx, &actor, "equipment.equipment_type", id, None, &[]).await?;
            json!({ "key": key, "name": name })
        }
        _ => return Err(denied(&[])),
    };

    tx.commit().await?;
    Ok(entry)
}

fn denied(permissions: &[&str]) -> ForgaError {
    let mut error = ForgaError::new(axum::http::StatusCode::FORBIDDEN, "auth.forbidden");
    error.body.permissions = Some(permissions.iter().map(|p| p.to_string()).collect());
    error
}

/// Nest `MappingStore.remember` for `core.import_mapping` after a table-import apply.
pub async fn remember_core_mappings(
    pool: &PgPool,
    user: &AuthedUser,
    profile: &str,
    used: &[UsedMapping],
) -> ApiResult<()> {
    if used.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    for mapping in used {
        let normalized = mapping_normalized(&mapping.value);
        let existing =
            sqlx::query("select id, key from core.import_mapping where kind = $1 and normalized = $2 for update")
                .bind(&mapping.kind)
                .bind(&normalized)
                .fetch_optional(&mut *tx)
                .await?;
        match existing {
            Some(row) if row.get::<String, _>("key") == mapping.key => {
                let id: Uuid = row.get("id");
                sqlx::query("update core.import_mapping set last_used_at = now() where id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            Some(row) => {
                let id: Uuid = row.get("id");
                let before = history::load_fields(&mut tx, CORE_MAPPING, id, &[], &[])
                    .await?
                    .unwrap_or_default();
                sqlx::query(
                    r#"update core.import_mapping set key = $2, value = $3, profile = $4, created_by = $5,
                       created_at = now(), last_used_at = now() where id = $1"#,
                )
                .bind(id)
                .bind(&mapping.key)
                .bind(&mapping.value)
                .bind(profile)
                .bind(&user.display_name)
                .execute(&mut *tx)
                .await?;
                history::record_updated(
                    &mut tx,
                    &HistoryActor::from(user),
                    CORE_MAPPING,
                    id,
                    None,
                    &before,
                    &[],
                )
                .await?;
            }
            None => {
                let id = Uuid::now_v7();
                sqlx::query(
                    r#"insert into core.import_mapping (id, kind, value, normalized, key, profile, created_by, created_at, last_used_at)
                       values ($1, $2, $3, $4, $5, $6, $7, now(), now())"#,
                )
                .bind(id)
                .bind(&mapping.kind)
                .bind(&mapping.value)
                .bind(&normalized)
                .bind(&mapping.key)
                .bind(profile)
                .bind(&user.display_name)
                .execute(&mut *tx)
                .await?;
                history::record_created(&mut tx, &HistoryActor::from(user), CORE_MAPPING, id, None, &[]).await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(de: &str) -> Value {
        json!({ "de": de, "en": de })
    }

    fn targets(pairs: &[(&str, &str)]) -> HashMap<String, Value> {
        pairs.iter().map(|(k, n)| (k.to_string(), name(n))).collect()
    }

    fn user_with(permissions: &[&str]) -> AuthedUser {
        AuthedUser {
            id: uuid::Uuid::nil(),
            username: "user".into(),
            display_name: "User".into(),
            person_id: None,
            language: "de".into(),
            email: None,
            receive_digest: false,
            hidden_tasks: Value::Null,
            permissions: permissions.iter().map(|p| (p.to_string(), json!("brigade"))).collect(),
            elevated_until: None,
            session_persistent: false,
            mfa_enrolled: false,
            password_hash_present: false,
            oidc_subject: None,
            locked_permissions: HashMap::new(),
            session_id: None,
            idle_minutes: None,
            impersonator: None,
            via_token: false,
        }
    }

    #[test]
    fn rejects_unknown_lookups_and_target_keys() {
        let colors = targets(&[("red", "Rot"), ("blue", "Blau")]);
        let unknown = check_kind_mappings("shape", &json!({ "Kreis": "circle" }), None).unwrap_err();
        assert_eq!(unknown.body.code, "imports.unknownLookup");
        let target = check_kind_mappings("color", &json!({ "Grün": "green" }), Some(&colors)).unwrap_err();
        assert_eq!(target.body.code, "imports.unknownMappingTarget");
        assert_eq!(target.body.params, Some(json!({ "kind": "color", "value": "Grün", "key": "green" })));
        assert!(check_kind_mappings("color", &json!({ "Grün": "blue" }), Some(&colors)).is_ok());
    }

    #[test]
    fn tells_active_inactive_and_deleted_targets_apart() {
        let active = targets(&[("red", "Rot"), ("other:none", "Keine")]);
        let mut all = active.clone();
        all.insert("grey".into(), json!({ "de": "Grau", "en": "Grey" }));
        let state = |key: &str| classify_target(key, &active, &all);
        assert_eq!((state("red").state, state("red").name), (MappingTargetState::Active, Some(name("Rot"))));
        assert_eq!((state("grey").state, state("grey").name), (MappingTargetState::Inactive, Some(json!({ "de": "Grau", "en": "Grey" }))));
        assert_eq!((state("green").state, state("green").name), (MappingTargetState::Deleted, None));
        assert_eq!(state("other:none").state, MappingTargetState::Active);
        // A lookup nobody offers has no targets at all: everything counts as deleted.
        let none = HashMap::new();
        assert_eq!(classify_target("circle", &none, &none).state, MappingTargetState::Deleted);
    }

    #[test]
    fn offers_creating_entries_only_with_the_permission() {
        let creatable = |infos: &[Value], kind: &str| infos.iter().find(|i| i["kind"] == kind).map(|i| i["creatable"].clone());
        let without = lookup_infos(&user_with(&[]));
        assert!(without.iter().all(|i| i["creatable"] == false));
        let with = lookup_infos(&user_with(&["masterdata.catalogs.manage"]));
        assert_eq!(creatable(&with, "rank"), Some(json!(true)));
        assert_eq!(creatable(&with, "vehicle"), Some(json!(false)));
        let equipment = lookup_infos(&user_with(&["equipment.settings.manage"]));
        let entry = equipment.iter().find(|i| i["kind"] == "equipment-type").unwrap();
        assert_eq!((entry["creatable"].clone(), entry["createCategoryKind"].clone()), (json!(true), json!("equipment-category")));
    }

    #[test]
    fn extras_of_other_modules_carry_their_module_prefix() {
        for key in ["incidents:during-working-hours", "incidents:loss-of-earnings", "incidents:ignore"] {
            assert!(function_extra_name(key).is_some());
        }
        assert!(function_extra_name("none").is_none());
    }
}
