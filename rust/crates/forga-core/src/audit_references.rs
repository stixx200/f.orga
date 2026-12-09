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
        if !insert_kind(&mut map, kind, keys, actions, uuid, resolve) {
            tracing::warn!(kind, "audit reference kind already registered");
        }
    }
}

/// Adds a kind to a registry map; `false` (and nothing changed) if the kind is already there.
fn insert_kind<F, Fut>(
    map: &mut HashMap<&'static str, Kind>,
    kind: &'static str,
    keys: &'static [&'static str],
    actions: Option<&'static [&'static str]>,
    uuid: bool,
    resolve: F,
) -> bool
where
    F: Fn(AuthState, AuthedUser, Vec<String>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ApiResult<HashMap<String, Value>>> + Send + 'static,
{
    if map.contains_key(kind) {
        return false;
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
    true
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
    resolve_in(&snapshot, auth, user, entries).await
}

async fn resolve_in(
    snapshot: &HashMap<&'static str, Kind>,
    auth: &AuthState,
    user: &AuthedUser,
    entries: &[(String, Value)],
) -> ApiResult<Vec<Map<String, Value>>> {
    let mut found: Vec<HashMap<String, &'static str>> =
        entries.iter().map(|_| HashMap::new()).collect();
    let mut ids_by_kind: HashMap<&'static str, HashSet<String>> = HashMap::new();

    for (index, (action, details)) in entries.iter().enumerate() {
        visit(
            details,
            None,
            action,
            snapshot,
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
                    let mut target = json!({ "label": r.get::<Value, _>("name") });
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
        "mcp" => ("MCP-Server", "MCP server"),
        "privacy" => ("Datenschutz", "Data protection"),
        "personal" => ("Persönlicher Zugang", "Personal access"),
        _ => return None,
    };
    Some(json!({ "de": de, "en": en }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::Db;
    use std::sync::Mutex;

    const P1: &str = "01a18304-b483-76b0-aeb6-5d355279ca35";
    const P2: &str = "01a18304-b483-76b0-aeb6-5d355279ca36";
    const GONE: &str = "01a18304-b483-76b0-aeb6-5d355279ca37";
    const L1: &str = "01a18304-b483-76b0-aeb6-5d355279ca38";

    type Calls = Arc<Mutex<Vec<Vec<String>>>>;

    fn state() -> (AuthState, AuthedUser) {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://forga:forga@127.0.0.1:1/forga")
            .expect("lazy pool");
        let config = Config {
            database_url: String::new(),
            stage: "test".into(),
            public_url: None,
            trust_proxy: None,
            secure_cookies: false,
            secret_key: None,
            setup_token: None,
            listen: String::new(),
            rust_modules: Default::default(),
            login_lock: false,
        };
        let user = AuthedUser {
            id: Uuid::nil(),
            username: "user".into(),
            display_name: "User".into(),
            person_id: None,
            language: "de".into(),
            email: None,
            receive_digest: false,
            hidden_tasks: Value::Null,
            permissions: HashMap::new(),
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
        };
        (AuthState { db: Db { pool }, config: Arc::new(config) }, user)
    }

    /// The registry of the Nest spec: persons, core lists (`lists.`, no UUIDs) and promotion lists (`promotions.`).
    fn setup(person_calls: Calls, fail_persons: bool) -> (HashMap<&'static str, Kind>, Calls, Calls) {
        let mut map = HashMap::new();
        let list_calls: Calls = Arc::default();
        let promotion_calls: Calls = Arc::default();
        let calls = person_calls.clone();
        insert_kind(&mut map, "masterdata.person", &["personId", "previousPersonId"], None, true, move |_, _, ids| {
            let calls = calls.clone();
            async move {
                calls.lock().unwrap().push(ids.clone());
                if fail_persons {
                    return Err(crate::error::ForgaError::new(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal.error"));
                }
                Ok(ids
                    .into_iter()
                    .filter(|id| id != GONE)
                    .map(|id| {
                        let label = if id == P1 { "Muster, Max" } else { "Beispiel, Eva" };
                        let to = format!("/masterdata/persons/{id}");
                        (id, json!({ "label": label, "to": to }))
                    })
                    .collect())
            }
        });
        let calls = list_calls.clone();
        insert_kind(&mut map, "core.list", &["listId"], Some(&["lists."]), false, move |_, _, ids| {
            let calls = calls.clone();
            async move {
                calls.lock().unwrap().push(ids.clone());
                Ok(ids.into_iter().map(|id| (id, json!({ "label": { "de": "Liste", "en": "List" } }))).collect())
            }
        });
        let calls = promotion_calls.clone();
        insert_kind(&mut map, "promotions.list", &["listId"], Some(&["promotions."]), true, move |_, _, ids| {
            let calls = calls.clone();
            async move {
                calls.lock().unwrap().push(ids.clone());
                Ok(ids.into_iter().map(|id| (id, json!({ "label": "Beförderungen 2026" }))).collect())
            }
        });
        (map, list_calls, promotion_calls)
    }

    fn entry(action: &str, details: Value) -> (String, Value) {
        (action.to_string(), details)
    }

    #[tokio::test]
    async fn resolves_all_entries_of_a_page_with_one_call_per_kind() {
        let person_calls: Calls = Arc::default();
        let (map, _, _) = setup(person_calls.clone(), false);
        let (auth, user) = state();
        let result = resolve_in(
            &map,
            &auth,
            &user,
            &[
                entry("data.person-exported", json!({ "personId": P1 })),
                entry("users.person-linked", json!({ "personId": P2, "previousPersonId": P1 })),
                entry("promotions.list-executed", json!({ "promotions": [{ "personId": P2, "rank": "OFM" }] })),
            ],
        )
        .await
        .unwrap();
        let calls = person_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let mut ids = calls[0].clone();
        ids.sort();
        assert_eq!(ids, vec![P1.to_string(), P2.to_string()]);
        assert_eq!(result[0][P1], json!({ "kind": "masterdata.person", "label": "Muster, Max", "to": format!("/masterdata/persons/{P1}") }));
        let mut keys: Vec<&String> = result[1].keys().collect();
        keys.sort();
        assert_eq!(keys, vec![P1, P2]);
        assert_eq!(result[2][P2]["label"], "Beispiel, Eva");
    }

    #[tokio::test]
    async fn reports_ids_the_resolver_does_not_know_as_deleted() {
        let (map, _, _) = setup(Arc::default(), false);
        let (auth, user) = state();
        let result = resolve_in(&map, &auth, &user, &[entry("data.person-exported", json!({ "personId": GONE }))]).await.unwrap();
        assert_eq!(result[0][GONE], json!({ "kind": "masterdata.person", "label": null }));
    }

    #[tokio::test]
    async fn prefers_the_kind_limited_to_the_action_and_skips_values_that_are_no_uuid() {
        let (map, list_calls, promotion_calls) = setup(Arc::default(), false);
        let (auth, user) = state();
        let result = resolve_in(
            &map,
            &auth,
            &user,
            &[
                entry("lists.exported", json!({ "listId": "masterdata.persons" })),
                entry("promotions.list-decided", json!({ "listId": L1 })),
                entry("promotions.list-decided", json!({ "listId": "not-a-uuid" })),
                entry("other.action", json!({ "listId": L1 })),
            ],
        )
        .await
        .unwrap();
        assert_eq!(*list_calls.lock().unwrap(), vec![vec!["masterdata.persons".to_string()]]);
        assert_eq!(*promotion_calls.lock().unwrap(), vec![vec![L1.to_string()]]);
        assert_eq!(result[0]["masterdata.persons"]["kind"], "core.list");
        assert_eq!(result[1][L1]["kind"], "promotions.list");
        assert!(result[2].is_empty());
        assert!(result[3].is_empty());
    }

    #[tokio::test]
    async fn resolves_attachment_owners_by_their_kind() {
        let (map, _, _) = setup(Arc::default(), false);
        let (auth, user) = state();
        let result = resolve_in(
            &map,
            &auth,
            &user,
            &[entry("attachments.added", json!({ "ownerType": "masterdata.person", "ownerId": P1, "fileName": "a.pdf" }))],
        )
        .await
        .unwrap();
        assert_eq!(result[0][P1]["label"], "Muster, Max");
    }

    #[tokio::test]
    async fn leaves_the_ids_of_a_failing_resolver_unresolved() {
        let (map, _, _) = setup(Arc::default(), true);
        let (auth, user) = state();
        let result = resolve_in(&map, &auth, &user, &[entry("data.person-exported", json!({ "personId": P1 }))]).await.unwrap();
        assert!(result[0].is_empty());
    }

    #[test]
    fn a_kind_registered_twice_does_not_replace_the_first() {
        let (mut map, _, _) = setup(Arc::default(), false);
        let added = insert_kind(&mut map, "masterdata.person", &["personId"], None, true, |_, _, _| async { Ok(HashMap::new()) });
        assert!(!added);
        assert_eq!(map["masterdata.person"].keys, vec!["personId", "previousPersonId"]);
    }
}
