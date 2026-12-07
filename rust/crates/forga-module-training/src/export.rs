//! Nest `TrainingData.exportAll` / `exportPerson` → `ExportRegistry`.

use forga_core::data_api::{self, dump_table, nest_row};
use forga_core::error::ApiResult;
use serde_json::{json, Value};
use sqlx::Row;

const ATTENDANCE: &[(&str, &str)] = &[("sessionId", "session")];

/// Nest `ExportRegistry.register('training', …)`.
pub fn register_export() {
    data_api::register_export_with_person(
        "training",
        |auth, _user| async move { export_all(&auth).await },
        |auth, person_id| async move { export_person(&auth, &person_id).await },
    );
}

async fn export_all(auth: &forga_core::auth::AuthState) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    Ok(json!({
        "sessionTypes": dump_table(pool, "training.session_type", &[], &[]).await?,
        "sessions": dump_table(pool, "training.session", &[], &[]).await?,
        "attendance": dump_table(pool, "training.attendance", ATTENDANCE, &[]).await?,
    }))
}

async fn export_person(auth: &forga_core::auth::AuthState, person_id: &str) -> ApiResult<Value> {
    let rows = sqlx::query(
        r#"select to_jsonb(a) as attendance, to_jsonb(s) as session
           from training.attendance a
           join training.session s on s.id = a.session_id
           where a.person_id::text = $1
           order by s.starts_at"#,
    )
    .bind(person_id)
    .fetch_all(&auth.db.pool)
    .await?;
    let attendance: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let mut att = nest_row(r.get("attendance"), ATTENDANCE, &[]);
            let session = nest_row(r.get("session"), &[], &[]);
            if let Value::Object(ref mut map) = att {
                map.insert(
                    "session".into(),
                    json!({
                        "id": session.get("id"),
                        "title": session.get("title"),
                        "startsAt": session.get("startsAt"),
                    }),
                );
            }
            att
        })
        .collect();
    Ok(json!({ "attendance": attendance }))
}
