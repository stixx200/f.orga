//! Import profile catalog and remembered mappings (Phase 3).

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::auth::AuthState;
use crate::error::ApiResult;

/// Snapshot of Nest `GET /api/core/imports/profiles` (static profile definitions).
const PROFILES_JSON: &str = include_str!("import_profiles.json");

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/imports/profiles", get(profiles))
        .route("/api/core/imports/mappings", get(mappings))
        .with_state(auth)
}

async fn profiles() -> ApiResult<Json<Value>> {
    let value: Value = serde_json::from_str(PROFILES_JSON).expect("import_profiles.json");
    Ok(Json(value))
}

/// Remembered value→key mappings. Target names need the Nest registry; without it we mark targets deleted.
async fn mappings(State(auth): State<AuthState>) -> ApiResult<Json<Value>> {
    let rows = sqlx::query(
        r#"select id, kind, value, key, profile, created_by, created_at, last_used_at
           from core.import_mapping
           order by kind, normalized"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;

    let profile_catalog: Value = serde_json::from_str(PROFILES_JSON).unwrap_or(Value::Null);
    let profile_name = |id: &str| -> Value {
        profile_catalog
            .as_array()
            .and_then(|arr| arr.iter().find(|p| p.get("id").and_then(|v| v.as_str()) == Some(id)))
            .and_then(|p| p.get("name").cloned())
            .unwrap_or(Value::Null)
    };

    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let profile: String = r.get("profile");
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "kind": r.get::<String, _>("kind"),
                "kindName": Value::Null,
                "value": r.get::<String, _>("value"),
                "key": r.get::<String, _>("key"),
                "targetName": Value::Null,
                "targetState": "deleted",
                "profile": profile.clone(),
                "profileName": profile_name(&profile),
                "createdBy": r.get::<Option<String>, _>("created_by"),
                "createdAt": r.get::<chrono::DateTime<chrono::Utc>, _>("created_at").to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "lastUsedAt": r.get::<chrono::DateTime<chrono::Utc>, _>("last_used_at").to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}
