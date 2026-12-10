//! The cost-recovery assessment of an incident (`cost_recovery.incident_assessment`): chargeable or not, with the reason.
//!
//! It is made when the cost notice is prepared (module `cost-recovery`), not when the incident is closed. The store is
//! shared here because the import of incidents (module `incidents`, MP-Feuer flag "chargeable") pre-marks incidents too.

use sqlx::PgConnection;

use crate::error::ApiResult;
use crate::history::{self, Fields, HistoryActor, HistoryEntry};

/// History entity of an assessment; the entity ID is the incident ID.
pub const ENTITY: &str = "cost_recovery.incident_assessment";

/// The stored assessment as history fields, `None` while the incident is not assessed.
pub async fn load_fields(conn: &mut PgConnection, incident_id: &str) -> ApiResult<Option<Fields>> {
    let row: Option<serde_json::Value> =
        sqlx::query_scalar("select to_jsonb(t) from cost_recovery.incident_assessment t where t.incident_id = $1")
            .bind(incident_id)
            .fetch_optional(conn)
            .await?;
    Ok(row.map(|row| history::fields_from_row(row, &[], &["incidentId"])))
}

async fn record(conn: &mut PgConnection, actor: &HistoryActor, incident_id: &str, action: &str, changes: serde_json::Value) -> ApiResult<()> {
    history::record_history(
        conn,
        actor,
        HistoryEntry { entity: ENTITY, entity_id: incident_id.to_string(), parent: None, action, changes },
    )
    .await
}

/// Stores the assessment (insert or update) and writes the history entry; `false` when nothing changed.
pub async fn upsert(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    incident_id: &str,
    chargeable: bool,
    reason: &str,
    set_by: &str,
) -> ApiResult<bool> {
    let before = load_fields(&mut *conn, incident_id).await?;
    if let Some(before) = &before {
        if before.get("chargeable") == Some(&serde_json::json!(chargeable)) && before.get("reason") == Some(&serde_json::json!(reason)) {
            return Ok(false);
        }
    }
    sqlx::query(
        r#"insert into cost_recovery.incident_assessment (incident_id, chargeable, reason, set_by, set_at)
           values ($1, $2, $3, $4, now())
           on conflict (incident_id) do update
           set chargeable = excluded.chargeable, reason = excluded.reason, set_by = excluded.set_by, set_at = excluded.set_at"#,
    )
    .bind(incident_id)
    .bind(chargeable)
    .bind(reason)
    .bind(set_by)
    .execute(&mut *conn)
    .await?;
    let after = load_fields(&mut *conn, incident_id).await?.unwrap_or_default();
    match before {
        None => record(conn, actor, incident_id, history::CREATED, history::created_changes(&after)).await?,
        Some(before) => {
            if let Some(changes) = history::updated_changes(&before, &after) {
                record(conn, actor, incident_id, history::UPDATED, changes).await?;
            }
        }
    }
    Ok(true)
}

/// A source system marks the incident chargeable (MP-Feuer import): only an incident without assessment is marked, with
/// an empty reason that whoever prepares the notice completes. An existing assessment is never changed or removed.
pub async fn pre_mark_chargeable(conn: &mut PgConnection, actor: &HistoryActor, incident_id: &str, set_by: &str) -> ApiResult<bool> {
    if load_fields(&mut *conn, incident_id).await?.is_some() {
        return Ok(false);
    }
    upsert(conn, actor, incident_id, true, "", set_by).await
}

/// Removes the assessment of an incident together with its history entries (retention: incident deleted).
pub async fn delete_for(conn: &mut PgConnection, incident_ids: &[String]) -> Result<(), sqlx::Error> {
    sqlx::query("delete from cost_recovery.incident_assessment where incident_id = any($1)")
        .bind(incident_ids)
        .execute(&mut *conn)
        .await?;
    sqlx::query("delete from core.history where entity = $1 and entity_id = any($2)")
        .bind(ENTITY)
        .bind(incident_ids)
        .execute(&mut *conn)
        .await?;
    Ok(())
}
