//! Nest promotions `ExportRegistry` (lists + exclusions; person Art. 15).

use forga_core::data_api::{self, dump_by_person, dump_table, nest_row};
use forga_core::error::ApiResult;
use serde_json::{json, Value};
use sqlx::Row;

/// Nest `ExportRegistry.register('promotions', …)`.
pub fn register_export() {
    data_api::register_export_with_person(
        "promotions",
        |auth, _user| async move { export_all(&auth).await },
        |auth, person_id| async move { export_person(&auth, &person_id).await },
    );
}

async fn export_all(auth: &forga_core::auth::AuthState) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    Ok(json!({
        "lists": dump_table(pool, "promotions.promotion_list", &[], &[]).await?,
        "exclusions": dump_table(pool, "promotions.exclusion", &[], &[]).await?,
    }))
}

async fn export_person(auth: &forga_core::auth::AuthState, person_id: &str) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let exclusions = dump_by_person(pool, "promotions.exclusion", person_id, &[], &[]).await?;
    let lists = sqlx::query(r#"select to_jsonb(t) from promotions.promotion_list t order by t.reference_date"#)
        .fetch_all(pool)
        .await
        .unwrap_or_else(forga_core::error::log_default);
    let mut list_entries = Vec::new();
    for row in lists {
        let raw: Value = row.try_get(0).unwrap_or(Value::Null);
        let list = nest_row(raw, &[], &[]);
        let entries = list
            .get("entries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for entry in entries {
            let matches = entry
                .get("personId")
                .and_then(Value::as_str)
                .is_some_and(|id| id == person_id);
            if !matches {
                continue;
            }
            list_entries.push(json!({
                "listId": list.get("id"),
                "title": list.get("title"),
                "referenceDate": list.get("referenceDate"),
                "effectiveDate": list.get("effectiveDate"),
                "status": list.get("status"),
                "entry": entry,
            }));
        }
    }
    Ok(json!({
        "exclusions": exclusions,
        "listEntries": list_entries,
    }))
}
