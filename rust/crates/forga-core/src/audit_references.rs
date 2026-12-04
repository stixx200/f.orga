//! Nest `AuditReferenceRegistry`: resolve IDs in audit `details` to labels (and optional routes).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use serde_json::{json, Map, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::auth::{AuthState, AuthedUser};
use crate::error::ApiResult;
use crate::list_names;
use crate::modules_api;

type ResolveFuture = Pin<Box<dyn Future<Output = ApiResult<HashMap<String, Value>>> + Send>>;
type ResolveFn = Arc<dyn Fn(AuthState, AuthedUser, Vec<String>) -> ResolveFuture + Send + Sync>;

#[derive(Clone)]
struct Kind {
    keys: Vec<&'static str>,
    actions: Option<Vec<&'static str>>,
    uuid: bool,
    resolve: ResolveFn,
}

fn registry() -> &'static RwLock<HashMap<&'static str, Kind>> {
    static REG: OnceLock<RwLock<HashMap<&'static str, Kind>>> = OnceLock::new();
    REG.get_or_init(|| RwLock::new(HashMap::new()))
}

fn matches_action(patterns: &[&str], action: &str) -> bool {
    patterns.iter().any(|p| {
        if p.ends_with('.') {
            action.starts_with(p)
        } else {
            action == *p
        }
    })
}

fn is_uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok()
}

/// Registers one kind (Nest `AuditReferenceRegistry.register`). `kind` must be unique.
pub fn register<F, Fut>(
    kind: &'static str,
    keys: &'static [&'static str],
    actions: Option<&'static [&'static str]>,
    uuid: bool,
    resolve: F,
) where
    F: Fn(AuthState, AuthedUser, Vec<String>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ApiResult<HashMap<String, Value>>> + Send + 'static,
{
    if let Ok(mut map) = registry().write() {
        if map.contains_key(kind) {
            tracing::warn!(kind, "audit reference kind already registered");
            return;
        }
        map.insert(
            kind,
            Kind {
                keys: keys.to_vec(),
                actions: actions.map(|a| a.to_vec()),
                uuid,
                resolve: Arc::new(move |auth, user, ids| Box::pin(resolve(auth, user, ids))),
            },
        );
    }
}

fn kind_of<'a>(
    map: &'a HashMap<&'static str, Kind>,
    key: &str,
    action: &str,
) -> Option<(&'static str, &'a Kind)> {
    let mut general = None;
    for (kind, definition) in map {
        if !definition.keys.iter().any(|k| *k == key) {
            continue;
        }
        match &definition.actions {
            Some(patterns) if matches_action(patterns, action) => return Some((*kind, definition)),
            Some(_) => {}
            None => general = Some((*kind, definition)),
        }
    }
    general
}

fn add_id(
    kind: &'static str,
    definition: &Kind,
    id: &str,
    into: &mut HashMap<String, &'static str>,
    ids_by_kind: &mut HashMap<&'static str, HashSet<String>>,
) {
    if definition.uuid && !is_uuid(id) {
        return;
    }
    into.insert(id.to_string(), kind);
    ids_by_kind.entry(kind).or_default().insert(id.to_string());
}

fn visit(
    value: &Value,
    key: Option<&str>,
    action: &str,
    map: &HashMap<&'static str, Kind>,
    into: &mut HashMap<String, &'static str>,
    ids_by_kind: &mut HashMap<&'static str, HashSet<String>>,
) {
    match value {
        Value::Array(items) => {
            for item in items {
                visit(item, key, action, map, into, ids_by_kind);
            }
        }
        Value::Object(obj) => {
            for (k, v) in obj {
                visit(v, Some(k.as_str()), action, map, into, ids_by_kind);
            }
        }
        Value::String(id) if !id.is_empty() => {
            if let Some(key) = key {
                if let Some((kind, definition)) = kind_of(map, key, action) {
                    add_id(kind, definition, id, into, ids_by_kind);
                }
            }
        }
        _ => {}
    }
}

/// Resolves references for a page of audit entries (Nest `AuditReferenceRegistry.resolve`).
pub async fn resolve(
    auth: &AuthState,
    user: &AuthedUser,
    entries: &[(String, Value)],
) -> ApiResult<Vec<Map<String, Value>>> {
    let snapshot: HashMap<&'static str, Kind> = registry()
        .read()
        .map_err(|_| {
            crate::error::ForgaError::new(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal.error")
        })?
        .clone();

    let mut found: Vec<HashMap<String, &'static str>> =
        entries.iter().map(|_| HashMap::new()).collect();
    let mut ids_by_kind: HashMap<&'static str, HashSet<String>> = HashMap::new();

    for (index, (action, details)) in entries.iter().enumerate() {
        visit(
            details,
            None,
            action,
            &snapshot,
            &mut found[index],
            &mut ids_by_kind,
        );
        // Attachments name their owner by kind (`ownerType`) and ID.
        let owner_type = details.get("ownerType").and_then(Value::as_str);
        let owner_id = details.get("ownerId").and_then(Value::as_str);
        if let (Some(owner_type), Some(owner_id)) = (owner_type, owner_id) {
            if let Some((kind, definition)) = snapshot.get_key_value(owner_type) {
                add_id(kind, definition, owner_id, &mut found[index], &mut ids_by_kind);
            }
        }
    }

    let mut resolved: HashMap<&'static str, Option<HashMap<String, Value>>> = HashMap::new();
    for (kind, ids) in &ids_by_kind {
        let Some(definition) = snapshot.get(kind) else {
            continue;
        };
        let id_list: Vec<String> = ids.iter().cloned().collect();
        match (definition.resolve)(auth.clone(), user.clone(), id_list).await {
            Ok(targets) => {
                resolved.insert(kind, Some(targets));
            }
            Err(error) => {
                tracing::warn!(kind, error = %error, "audit reference resolve failed");
                resolved.insert(kind, None);
            }
        }
    }

    Ok(found
        .into_iter()
        .map(|ids| {
            let mut references = Map::new();
            for (id, kind) in ids {
                let Some(Some(targets)) = resolved.get(kind) else {
                    continue;
                };
                let mut entry = targets
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| json!({ "label": null }));
                if let Some(obj) = entry.as_object_mut() {
                    obj.insert("kind".into(), json!(kind));
                }
                references.insert(id, entry);
            }
            references
        })
        .collect())
}

fn can(user: &AuthedUser, permission: &str) -> bool {
    user.permissions.contains_key(permission)
}

/// Core kinds (Nest `CoreAuditReferences`).
pub fn register_core() {
    register(
        "core.user",
        &["userId", "targetId"],
        None,
        true,
        |auth, _user, ids| async move {
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            if uuids.is_empty() {
                return Ok(HashMap::new());
            }
            let rows = sqlx::query(r#"select id, display_name from core."user" where id = any($1)"#)
                .bind(&uuids)
                .fetch_all(&auth.db.pool)
                .await?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    (
                        r.get::<Uuid, _>("id").to_string(),
                        json!({ "label": r.get::<String, _>("display_name") }),
                    )
                })
                .collect())
        },
    );

    register(
        "core.role",
        &["roleId"],
        None,
        true,
        |auth, user, ids| async move {
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            if uuids.is_empty() {
                return Ok(HashMap::new());
            }
            let to = can(&user, "core.roles.manage").then_some("/admin/roles");
            let rows = sqlx::query(r#"select id, name from core.role where id = any($1)"#)
                .bind(&uuids)
                .fetch_all(&auth.db.pool)
                .await?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    let mut target = json!({ "label": r.get::<String, _>("name") });
                    if let Some(to) = to {
                        target["to"] = json!(to);
                    }
                    (r.get::<Uuid, _>("id").to_string(), target)
                })
                .collect())
        },
    );

    register(
        "core.token",
        &["tokenId"],
        None,
        true,
        |auth, user, ids| async move {
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            if uuids.is_empty() {
                return Ok(HashMap::new());
            }
            let to = can(&user, "core.tokens.manage").then_some("/admin/tokens");
            let rows = sqlx::query(r#"select id, name from core.api_token where id = any($1)"#)
                .bind(&uuids)
                .fetch_all(&auth.db.pool)
                .await?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    let mut target = json!({ "label": r.get::<String, _>("name") });
                    if let Some(to) = to {
                        target["to"] = json!(to);
                    }
                    (r.get::<Uuid, _>("id").to_string(), target)
                })
                .collect())
        },
    );

    register(
        "core.module",
        &["moduleId", "module"],
        None,
        false,
        |_auth, _user, ids| async move {
            let mut result = HashMap::from([(
                "core".to_string(),
                json!({ "label": { "de": "Kern", "en": "Core" } }),
            )]);
            for id in modules_api::installed_ids() {
                if ids.iter().any(|x| x == id) {
                    if let Some(name) = module_name(id) {
                        result.insert(id.to_string(), json!({ "label": name }));
                    }
                }
            }
            Ok(result)
        },
    );

    register(
        "core.list",
        &["listId"],
        Some(&["lists."]),
        false,
        |_auth, _user, ids| async move {
            Ok(ids
                .into_iter()
                .filter_map(|id| {
                    let (de, en) = list_names::list_display_name(&id)?;
                    Some((id, json!({ "label": { "de": de, "en": en } })))
                })
                .collect())
        },
    );

    register(
        "core.import-profile",
        &["profile"],
        Some(&["imports."]),
        false,
        |_auth, _user, ids| async move {
            let catalog: Value =
                serde_json::from_str(include_str!("import_profiles.json")).unwrap_or(json!([]));
            Ok(ids
                .into_iter()
                .filter_map(|id| {
                    let name = catalog
                        .as_array()?
                        .iter()
                        .find(|p| p.get("id").and_then(Value::as_str) == Some(id.as_str()))?
                        .get("name")?
                        .clone();
                    Some((id, json!({ "label": name })))
                })
                .collect())
        },
    );

    register(
        "core.retention-category",
        &["category", "categories"],
        Some(&["retention."]),
        false,
        |_auth, _user, ids| async move {
            Ok(ids
                .into_iter()
                .filter_map(|id| {
                    let name = crate::retention::category_display_name(&id)?;
                    Some((id, json!({ "label": name })))
                })
                .collect())
        },
    );
}

fn module_name(id: &str) -> Option<Value> {
    let (de, en) = match id {
        "masterdata" => ("Stammdaten", "Master data"),
        "incidents" => ("Einsatzberichte", "Incident reports"),
        "training" => ("Dienste", "Services"),
        "respiratory-protection" => ("Atemschutz", "Respiratory protection"),
        "compensation" => ("Entschädigungen", "Compensation"),
        "equipment" => ("Geräte", "Equipment"),
        "cost-recovery" => ("Kostenersatz", "Cost recovery"),
        "promotions" => ("Beförderungen", "Promotions"),
        "clothing" => ("Kleiderkammer", "Clothing store"),
        "duty-officer" => ("Einsatzleiter vom Dienst", "Duty officer"),
        "info-terminal" => ("Infoterminal", "Info terminal"),
        "mp-feuer" => ("MP-Feuer", "MP-Feuer"),
        "backup" => ("Datensicherung", "Backup"),
        "privacy" => ("Datenschutz", "Data protection"),
        "personal" => ("Persönlicher Zugang", "Personal access"),
        _ => return None,
    };
    Some(json!({ "de": de, "en": en }))
}
