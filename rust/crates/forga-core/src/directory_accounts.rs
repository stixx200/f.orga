//! Which f.orga accounts the directory (Active Directory) verifies, when the mode is "only the selected accounts":
//! the list `users` of the settings section `directory`. Creating or switching an account changes the list in the
//! same transaction as the account.

use serde_json::{json, Value};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::ApiResult;
use crate::history::{self, HistoryActor, HistoryEntry};
use crate::settings_change::without_secrets;

/// Puts the account on the list `users` (`bound`) or takes it off. Returns whether the stored section changed (the
/// caller tells the listeners of the settings after the commit). Nothing changes when there is no section yet or
/// when the mode is "all accounts" (then every account without administrative rights is verified anyway).
pub async fn set_bound(conn: &mut PgConnection, actor: &HistoryActor, user_id: Uuid, bound: bool) -> ApiResult<bool> {
    let stored: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'directory' for update")
        .fetch_optional(&mut *conn)
        .await?;
    let Some(old) = stored else { return Ok(false) };
    if old.get("mode").and_then(Value::as_str).unwrap_or("listed") != "listed" {
        return Ok(false);
    }
    let id = user_id.to_string();
    let mut users: Vec<Value> = old.get("users").and_then(Value::as_array).cloned().unwrap_or_default();
    let present = users.iter().any(|u| u.as_str() == Some(id.as_str()));
    if present == bound {
        return Ok(false);
    }
    if bound {
        users.push(json!(id));
    } else {
        users.retain(|u| u.as_str() != Some(id.as_str()));
    }
    let mut value = old.clone();
    value["users"] = Value::Array(users);
    sqlx::query("update core.setting set value = $1, version = version + 1 where section = 'directory'")
        .bind(&value)
        .execute(&mut *conn)
        .await?;
    history::record_history(
        conn,
        actor,
        HistoryEntry {
            entity: "core.setting",
            entity_id: "directory".to_string(),
            parent: None,
            action: history::UPDATED,
            changes: json!({ "value": { "old": without_secrets("directory", &old), "new": without_secrets("directory", &value) } }),
        },
    )
    .await?;
    Ok(true)
}
