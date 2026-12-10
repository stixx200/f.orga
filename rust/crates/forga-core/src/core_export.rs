//! Nest `CoreExport` → `ExportRegistry.register('core', …)`.

use serde_json::{json, Value};
use sqlx::Row;

use crate::auth::{AuthState, AuthedUser};
use crate::data_api::{self, dump_table};
use crate::error::ApiResult;

const SETTINGS_MANAGE: &str = "core.settings.manage";

/// Registers the core module dump + person Art. 15 JSON.
pub fn register_export() {
    data_api::register_export_with_person(
        "core",
        |auth, user| async move { export_all(&auth, &user).await },
        |auth, person_id| async move { export_person(&auth, &person_id).await },
    );
}

async fn export_all(auth: &AuthState, user: &AuthedUser) -> ApiResult<Value> {
    let users = load_users(auth, None).await?;
    let roles = load_roles(auth).await?;
    let settings = load_settings(auth, user).await?;
    let tokens = dump_table(&auth.db.pool, "core.api_token", &[], &["tokenHash"]).await?;
    // Nest omits the secret hash; keep Nest field names (prefix, scopes, …).
    let api_tokens: Vec<Value> = tokens
        .into_iter()
        .map(|t| {
            json!({
                "id": t.get("id"),
                "name": t.get("name"),
                "kind": t.get("kind"),
                "scopes": t.get("scopes"),
                "prefix": t.get("prefix"),
                "createdAt": t.get("createdAt"),
                "expiresAt": t.get("expiresAt"),
                "revokedAt": t.get("revokedAt"),
            })
        })
        .collect();
    Ok(json!({
        "users": users,
        "roles": roles,
        "settings": settings,
        "apiTokens": api_tokens,
    }))
}

async fn export_person(auth: &AuthState, person_id: &str) -> ApiResult<Value> {
    let users = load_users(auth, Some(person_id)).await?;
    if users.is_empty() {
        return Ok(json!({ "users": [] }));
    }
    let ids: Vec<String> = users
        .iter()
        .filter_map(|u| u.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    let sessions = sqlx::query(
        r#"select s.user_id::text as user_id, s.created_at, s.expires_at,
                  s.impersonation_reason, i.display_name as impersonator_name
           from core.session s
           left join core."user" i on i.id = s.impersonator_id
           where s.user_id = any($1::uuid[])
           order by s.created_at"#,
    )
    .bind(&ids)
    .fetch_all(&auth.db.pool)
    .await?;
    let mut by_user: std::collections::HashMap<String, Vec<Value>> =
        std::collections::HashMap::new();
    for s in sessions {
        let uid: String = s.get("user_id");
        let created: chrono::DateTime<chrono::Utc> = s.get("created_at");
        let expires: chrono::DateTime<chrono::Utc> = s.get("expires_at");
        by_user.entry(uid).or_default().push(json!({
            "createdAt": created.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "expiresAt": expires.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "impersonatedBy": s.get::<Option<String>, _>("impersonator_name"),
            "impersonationReason": s.get::<Option<String>, _>("impersonation_reason"),
        }));
    }
    let users: Vec<Value> = users
        .into_iter()
        .map(|mut u| {
            let id = u.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            if let Value::Object(ref mut map) = u {
                map.insert(
                    "sessions".into(),
                    Value::Array(by_user.remove(&id).unwrap_or_default()),
                );
            }
            u
        })
        .collect();

    let audit_rows = sqlx::query(
        r#"select timestamp, user_id, impersonator_id, action, details
           from core.audit
           where user_id = any($1::text[])
              or impersonator_id = any($1::text[])
              or details->>'userId' = any($1::text[])
           order by timestamp"#,
    )
    .bind(&ids)
    .fetch_all(&auth.db.pool)
    .await
    .unwrap_or_else(crate::error::log_default);
    let audit: Vec<Value> = audit_rows
        .into_iter()
        .map(|r| {
            let ts: chrono::DateTime<chrono::Utc> = r.get("timestamp");
            json!({
                "timestamp": ts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "userId": r.get::<Option<String>, _>("user_id"),
                "impersonatorId": r.get::<Option<String>, _>("impersonator_id"),
                "action": r.get::<String, _>("action"),
                "details": r.get::<Value, _>("details"),
            })
        })
        .collect();

    Ok(json!({ "users": users, "audit": audit }))
}

async fn load_users(auth: &AuthState, person_id: Option<&str>) -> ApiResult<Vec<Value>> {
    let rows = if let Some(person_id) = person_id {
        sqlx::query(
            r#"select id, username, display_name, email, person_id, language, receive_digest,
                      active, technical, last_login, oidc_subject
               from core."user"
               where person_id::text = $1
               order by username"#,
        )
        .bind(person_id)
        .fetch_all(&auth.db.pool)
        .await?
    } else {
        sqlx::query(
            r#"select id, username, display_name, email, person_id, language, receive_digest,
                      active, technical, last_login, oidc_subject
               from core."user"
               order by username"#,
        )
        .fetch_all(&auth.db.pool)
        .await?
    };
    let ids: Vec<uuid::Uuid> = rows.iter().map(|r| r.get("id")).collect();
    let assignments = if ids.is_empty() {
        vec![]
    } else {
        sqlx::query(
            r#"select a.user_id, a.role_id, a.department_id, r.name as role_name
               from core.role_assignment a
               join core.role r on r.id = a.role_id
               where a.user_id = any($1)"#,
        )
        .bind(&ids)
        .fetch_all(&auth.db.pool)
        .await?
    };
    let mut roles_by_user: std::collections::HashMap<uuid::Uuid, Vec<Value>> =
        std::collections::HashMap::new();
    for a in assignments {
        let uid: uuid::Uuid = a.get("user_id");
        roles_by_user.entry(uid).or_default().push(json!({
            "roleId": a.get::<uuid::Uuid, _>("role_id").to_string(),
            "role": a.get::<Value, _>("role_name"),
            "departmentId": a.get::<Option<String>, _>("department_id"),
        }));
    }
    Ok(rows
        .into_iter()
        .map(|r| {
            let id: uuid::Uuid = r.get("id");
            let last: Option<chrono::DateTime<chrono::Utc>> = r.get("last_login");
            json!({
                "id": id.to_string(),
                "username": r.get::<String, _>("username"),
                "displayName": r.get::<String, _>("display_name"),
                "email": r.get::<Option<String>, _>("email"),
                "personId": r.get::<Option<String>, _>("person_id"),
                "language": r.get::<String, _>("language"),
                "receiveDigest": r.get::<bool, _>("receive_digest"),
                "active": r.get::<bool, _>("active"),
                "technical": r.get::<bool, _>("technical"),
                "lastLogin": last.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                "oidcLinked": r.get::<Option<String>, _>("oidc_subject").is_some(),
                "roles": roles_by_user.remove(&id).unwrap_or_default(),
            })
        })
        .collect())
}

async fn load_roles(auth: &AuthState) -> ApiResult<Vec<Value>> {
    let rows = sqlx::query(
        r#"select id, name, template_key, description, permissions, permissions_all_departments
           from core.role"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let mut roles: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<uuid::Uuid, _>("id").to_string(),
                "name": r.get::<Value, _>("name"),
                "templateKey": r.get::<Option<String>, _>("template_key"),
                "description": r.get::<Value, _>("description"),
                "permissions": r.get::<Value, _>("permissions"),
                "permissionsAllDepartments": r.get::<Value, _>("permissions_all_departments"),
            })
        })
        .collect();
    roles.sort_by(|a, b| {
        let da = a
            .pointer("/name/de")
            .and_then(Value::as_str)
            .unwrap_or("");
        let db = b
            .pointer("/name/de")
            .and_then(Value::as_str)
            .unwrap_or("");
        da.cmp(db)
    });
    Ok(roles)
}

async fn load_settings(auth: &AuthState, user: &AuthedUser) -> ApiResult<Value> {
    let rows = sqlx::query("select section, value from core.setting order by section")
        .fetch_all(&auth.db.pool)
        .await?;
    let mut out = serde_json::Map::new();
    for r in rows {
        let section: String = r.get("section");
        if !may_read(user, &section) {
            continue;
        }
        let value: Value = r.get("value");
        out.insert(section.clone(), redact(&section, value, user));
    }
    Ok(Value::Object(out))
}

struct Access {
    managers_only: bool,
    managers: &'static [&'static str],
    manager_fields: &'static [&'static str],
}

fn access_of(section: &str) -> Access {
    match section {
        "smtp" | "oidc" | "directory" | "retention" | "reminders" | "security" => Access {
            managers_only: true,
            managers: &[SETTINGS_MANAGE],
            manager_fields: &[],
        },
        "mp-feuer.remembered" => Access {
            managers_only: true,
            managers: &[SETTINGS_MANAGE, "mp-feuer.settings.manage"],
            manager_fields: &[],
        },
        "backup.general" => Access {
            managers_only: true,
            managers: &[SETTINGS_MANAGE, "backup.settings.manage"],
            manager_fields: &[],
        },
        "privacy.contacts"
        | "privacy.texts"
        | "privacy.selfServiceAccess"
        | "privacy.activities"
        | "privacy.consents" => Access {
            managers_only: true,
            managers: &["privacy.manage"],
            manager_fields: &[],
        },
        "training.general" => Access {
            managers_only: false,
            managers: &[SETTINGS_MANAGE, "training.settings.manage"],
            manager_fields: &["feedToken"],
        },
        _ => Access {
            managers_only: false,
            managers: &[SETTINGS_MANAGE],
            manager_fields: &[],
        },
    }
}

fn secret_fields(section: &str) -> &'static [&'static str] {
    match section {
        "smtp" => &["password"],
        "oidc" => &["clientSecret"],
        "directory" => &["bindPassword"],
        "backup.general" => &["passphraseEncrypted"],
        _ => &[],
    }
}

fn is_manager(user: &AuthedUser, section: &str, access: &Access) -> bool {
    let module = section.split_once('.').map(|(m, _)| m).filter(|m| *m != "core");
    access.managers.iter().any(|p| AuthState::can(user, p))
        || (access.managers == [SETTINGS_MANAGE]
            && module.is_some_and(|m| AuthState::can(user, &format!("{m}.settings.manage"))))
}

fn may_read(user: &AuthedUser, section: &str) -> bool {
    let access = access_of(section);
    if access.managers_only {
        is_manager(user, section, &access)
    } else {
        true
    }
}

fn redact(section: &str, value: Value, user: &AuthedUser) -> Value {
    let Value::Object(mut map) = value else {
        return value;
    };
    for field in secret_fields(section) {
        map.remove(*field);
    }
    let access = access_of(section);
    if !is_manager(user, section, &access) {
        for field in access.manager_fields {
            map.remove(*field);
        }
    }
    Value::Object(map)
}
