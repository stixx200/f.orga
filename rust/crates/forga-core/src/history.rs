//! Shared history writer (Nest `HistorySubscriber` → `core.history`).
//!
//! Nest writes one `core.history` row for every created / updated / deleted historized entity, in the transaction of
//! the change itself. Modules that write through SQL do the same with the helpers below, inside their transaction:
//!
//! ```ignore
//! let mut tx = pool.begin().await?;
//! sqlx::query("insert into clothing.article ...").execute(&mut *tx).await?;
//! history::record_created(&mut tx, &actor, "clothing.article", id, None, &[], &[]).await?;
//! tx.commit().await?;
//! ```
//!
//! Row shape (identical to Nest, see `libs/core/core-api/src/lib/history/history.subscriber.ts`):
//! - `entity` = `schema.table`, `entity_id` = primary key, optional parent (`parent_entity`, `parent_id`),
//! - `action` = `created` | `updated` | `deleted`,
//! - `changes` = `{ field: { old, new } }` with camelCase property names; `{}` for `deleted`; created entries carry
//!   every field (`old: null`), updated entries only the changed ones,
//! - technical fields (`version`, `createdAt`, `createdBy`, `updatedAt`, `updatedBy`) and the primary key never appear,
//! - JSON columns are stored as serialized strings (as MikroORM's change sets deliver them), timestamps as ISO-8601
//!   with milliseconds and `Z`.

use std::collections::BTreeMap;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Map, Value};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::auth::AuthedUser;
use crate::error::ApiResult;

/// Technical fields that never appear in the history (Nest `IGNORED`).
const IGNORED: &[&str] = &["id", "version", "createdAt", "createdBy", "updatedAt", "updatedBy"];

pub const CREATED: &str = "created";
pub const UPDATED: &str = "updated";
pub const DELETED: &str = "deleted";

/// SQL relation for an entity name (`core.user` → `core."user"`; `user` is reserved in PostgreSQL).
fn sql_relation(entity: &str) -> String {
    match entity.rsplit_once('.') {
        Some((schema, "user")) => format!("{schema}.\"user\""),
        _ => entity.to_string(),
    }
}

/// Who acted: `user_id` and, while an administrator acts as that user, the `impersonator_id`.
#[derive(Debug, Clone, Default)]
pub struct HistoryActor {
    pub user_id: Option<String>,
    pub impersonator_id: Option<String>,
}

impl HistoryActor {
    /// Changes without a user (jobs, imports).
    pub fn system() -> Self {
        Self::default()
    }

    pub fn user(id: impl Into<String>) -> Self {
        Self {
            user_id: Some(id.into()),
            impersonator_id: None,
        }
    }
}

impl From<&AuthedUser> for HistoryActor {
    // While an administrator acts as the user, the administrator is recorded as `impersonator_id`.
    fn from(user: &AuthedUser) -> Self {
        Self {
            user_id: Some(user.id.to_string()),
            impersonator_id: user.impersonator_id(),
        }
    }
}

/// Reference to the record whose history also shows an entry (e.g. the item of a defect).
#[derive(Debug, Clone)]
pub struct HistoryParent {
    pub entity: String,
    pub id: String,
}

impl HistoryParent {
    pub fn new(entity: impl Into<String>, id: impl ToString) -> Self {
        Self {
            entity: entity.into(),
            id: id.to_string(),
        }
    }
}

/// One entry to write.
#[derive(Debug, Clone)]
pub struct HistoryEntry<'a> {
    /// `schema.table`, e.g. `clothing.item`.
    pub entity: &'a str,
    pub entity_id: String,
    pub parent: Option<HistoryParent>,
    pub action: &'a str,
    /// `{ field: { old, new } }`.
    pub changes: Value,
}

/// Fields of a record in the shape of a history entry (camelCase keys → value).
pub type Fields = BTreeMap<String, Value>;

/// Writes one entry to `core.history` in the transaction of `conn`.
pub async fn record_history(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    entry: HistoryEntry<'_>,
) -> ApiResult<()> {
    sqlx::query(
        r#"insert into core.history
           (id, entity, entity_id, parent_entity, parent_id, action, changes, user_id, impersonator_id, "timestamp", token_id)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, now(), $10)"#,
    )
    .bind(Uuid::now_v7())
    .bind(entry.entity)
    .bind(&entry.entity_id)
    .bind(entry.parent.as_ref().map(|p| p.entity.clone()))
    .bind(entry.parent.as_ref().map(|p| p.id.clone()))
    .bind(entry.action)
    .bind(&entry.changes)
    .bind(&actor.user_id)
    .bind(&actor.impersonator_id)
    // A change made with an API token carries the token, so it differs from the user's own change.
    .bind(crate::personal_tokens::current_token())
    .execute(conn)
    .await?;
    Ok(())
}

/// `snake_case` column → `camelCase` property.
pub fn camel_case(column: &str) -> String {
    let mut out = String::with_capacity(column.len());
    let mut upper = false;
    for ch in column.chars() {
        if ch == '_' {
            upper = true;
        } else if upper {
            out.extend(ch.to_uppercase());
            upper = false;
        } else {
            out.push(ch);
        }
    }
    out
}

/// A value as MikroORM puts it into the change set: objects and arrays serialized, timestamps as ISO with `Z`.
fn display_value(value: Value) -> Value {
    match value {
        Value::Object(_) | Value::Array(_) => Value::String(value.to_string()),
        Value::String(text) => {
            if looks_like_timestamp(&text) {
                if let Ok(parsed) = DateTime::parse_from_rfc3339(&text) {
                    return Value::String(
                        parsed
                            .with_timezone(&Utc)
                            .to_rfc3339_opts(SecondsFormat::Millis, true),
                    );
                }
            }
            Value::String(text)
        }
        other => other,
    }
}

fn looks_like_timestamp(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 20
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[..4].iter().all(u8::is_ascii_digit)
}

/// Fields of a `to_jsonb(row)` value as history fields. `renames` maps a property to the name Nest uses (foreign
/// keys of relations: `("itemId", "item")`); `skip` names further properties that are not historized.
pub fn fields_from_row(row: Value, renames: &[(&str, &str)], skip: &[&str]) -> Fields {
    let Value::Object(map) = row else {
        return Fields::new();
    };
    map.into_iter()
        .filter_map(|(column, value)| {
            let mut name = camel_case(&column);
            if let Some((_, to)) = renames.iter().find(|(from, _)| *from == name) {
                name = (*to).to_string();
            }
            if IGNORED.contains(&name.as_str()) || skip.contains(&name.as_str()) {
                return None;
            }
            Some((name, display_value(value)))
        })
        .collect()
}

/// Increments `version` of a versioned record (call after `record_updated` returned `true`).
pub async fn bump_version(conn: &mut PgConnection, table: &str, id: Uuid) -> ApiResult<()> {
    debug_assert!(
        table.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.'),
        "table is interpolated into SQL"
    );
    let relation = sql_relation(table);
    let sql = format!("update {relation} set version = version + 1 where id = $1");
    sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id).execute(conn).await?;
    Ok(())
}

/// Current fields of a record (`select to_jsonb(t) from schema.table t where id = $1`); `None` when it does not exist.
pub async fn load_fields(
    conn: &mut PgConnection,
    table: &str,
    id: Uuid,
    renames: &[(&str, &str)],
    skip: &[&str],
) -> ApiResult<Option<Fields>> {
    debug_assert!(
        table.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.'),
        "table is interpolated into SQL"
    );
    let relation = sql_relation(table);
    let sql = format!("select to_jsonb(t) from {relation} t where t.id = $1");
    let row: Option<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(id)
        .fetch_optional(conn)
        .await?;
    Ok(row.map(|row| fields_from_row(row, renames, skip)))
}

/// `changes` of a created record: every field, `old: null`.
pub fn created_changes(fields: &Fields) -> Value {
    Value::Object(
        fields
            .iter()
            .map(|(name, value)| (name.clone(), json!({ "old": Value::Null, "new": value })))
            .collect::<Map<_, _>>(),
    )
}

/// `changes` of an update: the fields that differ; `None` when nothing changed (Nest writes no entry then).
pub fn updated_changes(before: &Fields, after: &Fields) -> Option<Value> {
    let mut changes = Map::new();
    for (name, new) in after {
        let old = before.get(name).cloned().unwrap_or(Value::Null);
        if &old != new {
            changes.insert(name.clone(), json!({ "old": old, "new": new }));
        }
    }
    if changes.is_empty() {
        None
    } else {
        Some(Value::Object(changes))
    }
}

/// Entry for a record created in this transaction: reads the stored row and writes `created`.
pub async fn record_created(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    table: &str,
    id: Uuid,
    parent: Option<HistoryParent>,
    renames: &[(&str, &str)],
) -> ApiResult<()> {
    record_created_skipping(conn, actor, table, id, parent, renames, &[]).await
}

/// Like `record_created`; `skip` names fields Nest never set on creation (`undefined`, e.g. `cancelledAt`): they stay
/// out of the first entry, while explicit `null`s are listed.
pub async fn record_created_skipping(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    table: &str,
    id: Uuid,
    parent: Option<HistoryParent>,
    renames: &[(&str, &str)],
    skip: &[&str],
) -> ApiResult<()> {
    let Some(fields) = load_fields(conn, table, id, renames, skip).await? else {
        return Ok(());
    };
    record_history(
        conn,
        actor,
        HistoryEntry {
            entity: table,
            entity_id: id.to_string(),
            parent,
            action: CREATED,
            changes: created_changes(&fields),
        },
    )
    .await
}

/// Entry for a record updated in this transaction. `before` is `load_fields` taken before the update; nothing is
/// written when no historized field changed. Returns whether an entry was written (callers of versioned entities
/// bump `version` only then, like MikroORM, which issues no update for an unchanged entity).
pub async fn record_updated(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    table: &str,
    id: Uuid,
    parent: Option<HistoryParent>,
    before: &Fields,
    renames: &[(&str, &str)],
) -> ApiResult<bool> {
    record_updated_skipping(conn, actor, table, id, parent, before, renames, &[]).await
}

/// Like [`record_updated`]; `skip` must match the skip used when loading `before` (Nest hides `property.hidden`
/// on both sides — e.g. `User.passwordHash` — otherwise an update would invent a `null → value` change).
pub async fn record_updated_skipping(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    table: &str,
    id: Uuid,
    parent: Option<HistoryParent>,
    before: &Fields,
    renames: &[(&str, &str)],
    skip: &[&str],
) -> ApiResult<bool> {
    let Some(after) = load_fields(conn, table, id, renames, skip).await? else {
        return Ok(false);
    };
    let Some(changes) = updated_changes(before, &after) else {
        return Ok(false);
    };
    record_history(
        conn,
        actor,
        HistoryEntry {
            entity: table,
            entity_id: id.to_string(),
            parent,
            action: UPDATED,
            changes,
        },
    )
    .await?;
    Ok(true)
}

/// Entry for a record deleted in this transaction (`changes` is empty).
pub async fn record_deleted(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    table: &str,
    id: Uuid,
    parent: Option<HistoryParent>,
) -> ApiResult<()> {
    record_history(
        conn,
        actor,
        HistoryEntry {
            entity: table,
            entity_id: id.to_string(),
            parent,
            action: DELETED,
            changes: json!({}),
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camel_cases_columns() {
        assert_eq!(camel_case("minimum_stock"), "minimumStock");
        assert_eq!(camel_case("recorded_by_id"), "recordedById");
        assert_eq!(camel_case("key"), "key");
    }

    #[test]
    fn row_becomes_history_fields() {
        let row = json!({
            "id": "x", "version": 3, "article_key": "jacket", "item_id": "i1",
            "name": {"de": "A"}, "reported_at": "2026-11-24T10:04:37.332123+01:00", "notes": "2026"
        });
        let fields = fields_from_row(row, &[("itemId", "item")], &[]);
        assert!(!fields.contains_key("id") && !fields.contains_key("version"));
        assert_eq!(fields["articleKey"], json!("jacket"));
        assert_eq!(fields["item"], json!("i1"));
        assert_eq!(fields["name"], json!("{\"de\":\"A\"}"));
        assert_eq!(fields["reportedAt"], json!("2026-11-24T09:04:37.332Z"));
        assert_eq!(fields["notes"], json!("2026"));
    }

    #[test]
    fn update_lists_only_changed_fields() {
        let before: Fields = [("status".into(), json!("stock")), ("size".into(), json!("M"))].into();
        let after: Fields = [("status".into(), json!("issued")), ("size".into(), json!("M"))].into();
        assert_eq!(
            updated_changes(&before, &after),
            Some(json!({"status": {"old": "stock", "new": "issued"}}))
        );
        assert_eq!(updated_changes(&after, &after), None);
    }

    #[test]
    fn created_has_old_null() {
        let fields: Fields = [("key".into(), json!("a"))].into();
        assert_eq!(created_changes(&fields), json!({"key": {"old": null, "new": "a"}}));
    }
}
