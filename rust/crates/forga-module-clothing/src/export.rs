//! Nest `ClothingData.exportAll` / `exportPerson` → `ExportRegistry`.

use forga_core::data_api::{self, dump_by_person, dump_table, dump_where};
use forga_core::error::ApiResult;
use serde_json::{json, Value};

/// ManyToOne `item` on care/inspection (Issue keeps plain `itemId` string property).
const ITEM: &[(&str, &str)] = &[("itemId", "item")];

/// Nest `ExportRegistry.register('clothing', …)`.
pub fn register_export() {
    data_api::register_export_with_person(
        "clothing",
        |auth, _user| async move { export_all(&auth).await },
        |auth, person_id| async move { export_person(&auth, &person_id).await },
    );
}

async fn export_all(auth: &forga_core::auth::AuthState) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    Ok(json!({
        "articles": dump_table(pool, "clothing.article", &[], &[]).await?,
        "items": dump_table(pool, "clothing.item", &[], &[]).await?,
        "issues": dump_table(pool, "clothing.issue", &[], &[]).await?,
        "care": dump_table(pool, "clothing.care", ITEM, &[]).await?,
        "inspections": dump_table(pool, "clothing.inspection", ITEM, &[]).await?,
        "sizeProfiles": dump_table(pool, "clothing.size_profile", &[], &[]).await?,
        "consumableReceipts": dump_table(pool, "clothing.consumable_receipt", &[], &[]).await?,
    }))
}

async fn export_person(auth: &forga_core::auth::AuthState, person_id: &str) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let profile = dump_by_person(pool, "clothing.size_profile", person_id, &[], &[])
        .await?
        .into_iter()
        .next();
    let sizes = profile.and_then(|p| p.get("sizes").cloned()).unwrap_or(Value::Null);
    Ok(json!({
        "issues": dump_by_person(pool, "clothing.issue", person_id, &[], &[]).await?,
        "heldItems": dump_where(
            pool,
            "clothing.item",
            "t.holder_id::text = $1",
            person_id,
            &[],
            &[],
        )
        .await?,
        "sizeProfile": sizes,
    }))
}
