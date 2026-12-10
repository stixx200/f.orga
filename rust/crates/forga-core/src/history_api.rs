//! Nest `GET /api/core/history/:entity/:id` with a [`HistoryAccessRegistry`].

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::auth::{AuthState, AuthedUser};
use crate::error::{ApiResult, ForgaError};
use crate::guard::{require_permission, require_user};

/// Nest `HistoryAccess`.
#[derive(Debug, Clone, Default)]
pub struct HistoryAccess {
    pub allowed: bool,
    pub hidden_fields: Vec<String>,
}

type CheckFuture = Pin<Box<dyn Future<Output = ApiResult<HistoryAccess>> + Send>>;
type CheckFn = Arc<dyn Fn(AuthState, AuthedUser, String) -> CheckFuture + Send + Sync>;

struct Registry {
    checks: HashMap<String, CheckFn>,
}

fn registry() -> &'static RwLock<Registry> {
    static REG: OnceLock<RwLock<Registry>> = OnceLock::new();
    REG.get_or_init(|| {
        RwLock::new(Registry {
            checks: HashMap::new(),
        })
    })
}

/// Nest `HistoryAccessRegistry.register`.
pub fn register<F, Fut>(entity: &str, check: F)
where
    F: Fn(AuthState, AuthedUser, String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ApiResult<HistoryAccess>> + Send + 'static,
{
    if let Ok(mut reg) = registry().write() {
        reg.checks.insert(
            entity.to_string(),
            Arc::new(move |auth, user, id| Box::pin(check(auth, user, id))),
        );
    }
}

/// Nest `registerPermission(entity, permission)`: allowed when the user can the permission.
pub fn register_permission(entity: &str, permission: &'static str) {
    register(entity, move |auth, user, _id| async move {
        match require_permission(&auth, &user, permission).await {
            Ok(()) => Ok(HistoryAccess {
                allowed: true,
                hidden_fields: vec![],
            }),
            Err(err) if err.body.code == "auth.forbidden" || err.body.code == "auth.stepUpRequired" => {
                if err.body.code == "auth.stepUpRequired" {
                    Err(err)
                } else {
                    Ok(HistoryAccess {
                        allowed: false,
                        hidden_fields: vec![],
                    })
                }
            }
            Err(err) => Err(err),
        }
    });
}

/// Core history entities (Nest `core.module` startup).
pub fn register_core() {
    register_permission("core.user", "core.users.manage");
    register_permission("core.role", "core.roles.manage");
    register_permission("core.retention_case", "core.retention.manage");
    register("core.import_mapping", |_auth, user, _id| async move {
        // Nest: `imports.available(user).length > 0` (any held import profile permission).
        Ok(HistoryAccess {
            allowed: crate::import_lookups::has_import_profile(&user),
            hidden_fields: vec![],
        })
    });
    register("core.setting", |auth, user, section| async move {
        // Nest: manager of the section or core.settings.manage / module settings.
        if crate::core_reads::may_manage_section(&user, &section) {
            return Ok(HistoryAccess {
                allowed: true,
                hidden_fields: vec![],
            });
        }
        if section.contains('.') {
            let module = section.split('.').next().unwrap_or("");
            let perm = format!("{module}.settings.manage");
            if AuthState::can(&user, &perm) {
                return Ok(HistoryAccess {
                    allowed: true,
                    hidden_fields: vec![],
                });
            }
            if auth.step_up_blocks(&user, &perm).await? {
                return Err(ForgaError::new(axum::http::StatusCode::FORBIDDEN, "auth.stepUpRequired")
                    .with_enrolled(user.mfa_enrolled));
            }
        }
        Ok(HistoryAccess {
            allowed: false,
            hidden_fields: vec![],
        })
    });
}

/// Nest `HistoryAccessRegistry.check` — used by privacy history redaction.
pub async fn check_access(auth: &AuthState, user: &AuthedUser, entity: &str, entity_id: &str) -> ApiResult<HistoryAccess> {
    let check = {
        let reg = registry().read().map_err(|_| ForgaError::new(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?;
        reg.checks.get(entity).cloned()
    };
    match check {
        Some(check) => check(auth.clone(), user.clone(), entity_id.to_string()).await,
        None => Ok(HistoryAccess {
            allowed: false,
            hidden_fields: vec![],
        }),
    }
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/history/{entity}/{id}", get(list_history))
        .with_state(auth)
}

async fn list_history(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((entity, entity_id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let access = check_access(&auth, &user, &entity, &entity_id).await?;
    if !access.allowed {
        return Err(ForgaError::not_found());
    }
    let hidden: HashSet<&str> = access.hidden_fields.iter().map(String::as_str).collect();
    let entries = sqlx::query(
        r#"select id, entity, entity_id, parent_entity, parent_id, action, changes, redactions,
                  user_id, impersonator_id, token_id, "timestamp"
           from core.history
           where (entity = $1 and entity_id = $2)
              or (parent_entity = $1 and parent_id = $2)
           order by "timestamp" desc, id desc"#,
    )
    .bind(&entity)
    .bind(&entity_id)
    .fetch_all(&auth.db.pool)
    .await?;
    let mut user_ids: Vec<String> = entries
        .iter()
        .flat_map(|e| {
            [
                e.get::<Option<String>, _>("user_id"),
                e.get::<Option<String>, _>("impersonator_id"),
            ]
        })
        .flatten()
        .collect();
    user_ids.sort();
    user_ids.dedup();
    let names: HashMap<String, String> = if user_ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query(r#"select id::text as id, display_name from core."user" where id::text = any($1)"#)
            .bind(&user_ids)
            .fetch_all(&auth.db.pool)
            .await?
            .into_iter()
            .map(|r| (r.get("id"), r.get("display_name")))
            .collect()
    };
    // Changes made with an API token name it ("über Token …"); a token that no longer exists leaves the name empty.
    let token_ids: Vec<Uuid> = entries.iter().filter_map(|e| e.get::<Option<Uuid>, _>("token_id")).collect();
    let token_names: HashMap<Uuid, String> = if token_ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query("select id, name from core.api_token where id = any($1)")
            .bind(&token_ids)
            .fetch_all(&auth.db.pool)
            .await?
            .into_iter()
            .map(|r| (r.get("id"), r.get("name")))
            .collect()
    };
    let items: Vec<Value> = entries
        .into_iter()
        .map(|e| {
            let entry_entity: String = e.get("entity");
            let changes: Value = e.get("changes");
            let redactions: Option<Value> = e.get("redactions");
            let mut out_changes = serde_json::Map::new();
            if let Some(obj) = changes.as_object() {
                for (field, change) in obj {
                    let redacted = redactions.as_ref().and_then(|r| r.get(field));
                    let mut marks = serde_json::Map::new();
                    if let Some(r) = redacted {
                        if let Some(old) = r.get("old").and_then(|o| o.get("at")) {
                            marks.insert("redactedOld".into(), old.clone());
                        }
                        if let Some(newv) = r.get("new").and_then(|o| o.get("at")) {
                            marks.insert("redactedNew".into(), newv.clone());
                        }
                    }
                    let masked = (entry_entity == entity && hidden.contains(field.as_str()))
                        || hidden.contains(entry_entity.as_str())
                        || hidden.contains(format!("{entry_entity}.{field}").as_str());
                    let mut field_change = if masked {
                        json!({ "old": null, "new": null, "hidden": true })
                    } else {
                        change.clone()
                    };
                    if let Some(obj) = field_change.as_object_mut() {
                        obj.extend(marks);
                    }
                    out_changes.insert(field.clone(), field_change);
                }
            }
            let user_id: Option<String> = e.get("user_id");
            let impersonator_id: Option<String> = e.get("impersonator_id");
            let ts: DateTime<Utc> = e.get("timestamp");
            let token_id: Option<Uuid> = e.get("token_id");
            json!({
                "id": e.get::<Uuid, _>("id").to_string(),
                "tokenId": token_id.map(|t| t.to_string()),
                "tokenName": token_id.and_then(|t| token_names.get(&t).cloned()),
                "entity": entry_entity,
                "entityId": e.get::<String, _>("entity_id"),
                "parentEntity": e.get::<Option<String>, _>("parent_entity"),
                "parentId": e.get::<Option<String>, _>("parent_id"),
                "action": e.get::<String, _>("action"),
                "changes": out_changes,
                "userId": user_id,
                "userName": user_id.as_ref().and_then(|id| names.get(id).cloned()),
                "impersonatorName": impersonator_id.as_ref().and_then(|id| names.get(id).cloned()),
                "timestamp": ts.to_rfc3339_opts(SecondsFormat::Millis, true),
            })
        })
        .collect();
    Ok(Json(Value::Array(items)))
}
