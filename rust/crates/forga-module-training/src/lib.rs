//! Training HTTP routes (Phase 4 – catalog reads aligned with Nest DTOs).

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/training/types", get(types))
        .with_state(auth)
}

async fn types(State(auth): State<AuthState>) -> ApiResult<Json<Value>> {
    let rows = sqlx::query(
        r#"select id, key, name, category, counts_for_participation, compensation, record,
                  active, sort_order, version
           from training.session_type
           order by sort_order asc, key asc"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "key": r.get::<String, _>("key"),
                "name": r.get::<Value, _>("name"),
                "category": r.get::<String, _>("category"),
                "countsForParticipation": r.get::<bool, _>("counts_for_participation"),
                "compensation": r.get::<String, _>("compensation"),
                "record": r.get::<Option<String>, _>("record"),
                "active": r.get::<bool, _>("active"),
                "sortOrder": r.get::<i32, _>("sort_order"),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}
