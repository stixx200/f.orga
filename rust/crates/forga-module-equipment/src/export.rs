//! Nest `EquipmentData.exportAll` / `exportPerson` → `ExportRegistry`.

use forga_core::data_api::{self, dump_table, nest_row};
use forga_core::error::ApiResult;
use serde_json::{json, Value};
use sqlx::Row;

const ITEM: &[(&str, &str)] = &[("itemId", "item")];

/// Nest `ExportRegistry.register('equipment', …)`.
pub fn register_export() {
    data_api::register_export_with_person(
        "equipment",
        |auth, _user| async move { export_all(&auth).await },
        |auth, person_id| async move { export_person(&auth, &person_id).await },
    );
}

async fn export_all(auth: &forga_core::auth::AuthState) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    Ok(json!({
        "categories": dump_table(pool, "equipment.category", &[], &[]).await?,
        "inspectionTypes": dump_table(pool, "equipment.inspection_type", &[], &[]).await?,
        "types": dump_table(pool, "equipment.equipment_type", &[], &[]).await?,
        "items": dump_table(pool, "equipment.item", &[], &[]).await?,
        "inspections": dump_table(pool, "equipment.inspection", ITEM, &[]).await?,
        "defects": dump_table(pool, "equipment.defect", ITEM, &[]).await?,
        "usage": dump_table(pool, "equipment.usage", ITEM, &[]).await?,
    }))
}

async fn export_person(auth: &forga_core::auth::AuthState, person_id: &str) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let user_ids: Vec<String> = sqlx::query_scalar(
        r#"select id::text from core."user" where person_id::text = $1"#,
    )
    .bind(person_id)
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default);

    let defects = if user_ids.is_empty() {
        vec![]
    } else {
        sqlx::query(
            r#"select to_jsonb(d) as defect, to_jsonb(i) as item
               from equipment.defect d
               join equipment.item i on i.id = d.item_id
               where d.reported_by_user_id = any($1)
               order by d.reported_at"#,
        )
        .bind(&user_ids)
        .fetch_all(pool)
        .await
        .unwrap_or_else(forga_core::error::log_default)
    };
    let reported_defects: Vec<Value> = defects
        .into_iter()
        .map(|r| {
            let mut d = nest_row(r.get("defect"), ITEM, &[]);
            let item = nest_row(r.get("item"), &[], &[]);
            if let Value::Object(ref mut map) = d {
                map.insert(
                    "item".into(),
                    json!({
                        "id": item.get("id"),
                        "inventoryNumber": item.get("inventoryNumber"),
                        "name": item.get("name"),
                    }),
                );
            }
            d
        })
        .collect();

    let inspections = sqlx::query(
        r#"select to_jsonb(insp) as inspection, to_jsonb(i) as item
           from equipment.inspection insp
           join equipment.item i on i.id = insp.item_id
           where insp.inspector_person_id = $1
           order by insp.date"#,
    )
    .bind(person_id)
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default);
    let inspections: Vec<Value> = inspections
        .into_iter()
        .map(|r| {
            let mut insp = nest_row(r.get("inspection"), ITEM, &[]);
            let item = nest_row(r.get("item"), &[], &[]);
            if let Value::Object(ref mut map) = insp {
                map.insert(
                    "item".into(),
                    json!({
                        "id": item.get("id"),
                        "inventoryNumber": item.get("inventoryNumber"),
                        "name": item.get("name"),
                    }),
                );
            }
            insp
        })
        .collect();

    let recent: Vec<Value> = if user_ids.is_empty() {
        vec![]
    } else {
        sqlx::query_scalar::<_, Value>(
            r#"select category_keys from equipment.recent_bulk_category where user_id = any($1)"#,
        )
        .bind(&user_ids)
        .fetch_all(pool)
        .await
        .unwrap_or_else(forga_core::error::log_default)
        .into_iter()
        .flat_map(|keys| match keys {
            Value::Array(arr) => arr,
            _ => vec![],
        })
        .collect()
    };

    Ok(json!({
        "reportedDefects": reported_defects,
        "inspections": inspections,
        "recentBulkCategories": recent,
    }))
}
