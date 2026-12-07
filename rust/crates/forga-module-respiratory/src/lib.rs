//! Respiratory-protection HTTP routes (status read API, evidence write API in `write`).

mod digest;
mod events;
mod export;
mod fitness;
mod import_common;
pub mod import_examinations;
pub mod import_stress_exercises;
mod lists;
mod person_data;
mod status_job;
mod write;

pub use events::register_events;
pub use status_job::register_jobs;
pub use write::personal_fitness_view;

/// Nest `RESPIRATORY_PROTECTION_FITNESS` / `FitnessLookup.colors` for other modules (incidents findings).
pub fn register_fitness_lookup() {
    forga_core::fitness_lookup::register_colors(|pool, ids, date| async move {
        write::fitness_colors(&pool, &ids, &date)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))
    });
    forga_core::fitness_lookup::register_personal_view(|pool, id| async move {
        write::personal_fitness_view(&pool, &id)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))
    });
}

/// Registers respiratory-protection `describePerson` / erasure handlers.
pub fn register_person_data() {
    person_data::register_person_data();
}

/// Nest `ExportRegistry.register('respiratory-protection', …)`.
pub fn register_export() {
    export::register_export();
}

/// Registers respiratory-protection ListRegistry templates.
pub fn register_lists() {
    lists::register_lists();
}

/// Nest respiratory history access for evidence.
pub fn register_history() {
    use forga_core::access::{can_in, grant, Grant};
    use forga_core::history_api::{self, HistoryAccess};
    use sqlx::Row;
    use uuid::Uuid;

    const READ: &str = "respiratory-protection.read";
    const EXAMINATIONS: &str = "respiratory-protection.examinations";

    history_api::register("respiratory_protection.evidence", |auth, user, id| async move {
        // Nest: evidence + person snapshot; examination → EXAMINATIONS, else READ, on a person department
        // (brigade-only when the person has no current membership).
        let Ok(uuid) = Uuid::parse_str(&id) else {
            return Ok(HistoryAccess {
                allowed: false,
                hidden_fields: vec![],
            });
        };
        let row = sqlx::query(
            r#"select e.kind, e.person_id::text as person_id
               from respiratory_protection.evidence e
               join masterdata.person p on p.id::text = e.person_id
               where e.id = $1"#,
        )
        .bind(uuid)
        .fetch_optional(&auth.db.pool)
        .await?;
        let Some(row) = row else {
            return Ok(HistoryAccess {
                allowed: false,
                hidden_fields: vec![],
            });
        };
        let kind: String = row.get("kind");
        let person_id: String = row.get("person_id");
        let permission = if kind == "examination" { EXAMINATIONS } else { READ };
        let depts: Vec<String> = sqlx::query_scalar(
            r#"select distinct m.department_id::text
               from masterdata.membership m
               where m.person_id = $1::uuid
                 and m."from" <= current_date
                 and (m."to" is null or m."to" >= current_date)"#,
        )
        .bind(&person_id)
        .fetch_all(&auth.db.pool)
        .await?;
        let allowed = if depts.is_empty() {
            grant(&user, permission) == Some(Grant::Brigade)
        } else {
            depts.iter().any(|d| can_in(&user, permission, d))
        };
        Ok(HistoryAccess {
            allowed,
            hidden_fields: vec![],
        })
    });
}

use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::Utc;
use chrono_tz::Europe::Berlin;
use forga_core::access::can_for_departments;
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use forga_core::guard::{require_permission, require_user};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;

use fitness::{
    evaluate_fitness, minimum_kilojoules, FitnessEvidence,
    QUALIFICATION_BREATHING_APPARATUS,
};

const READ: &str = "respiratory-protection.read";
const EXAMINATIONS: &str = "respiratory-protection.examinations";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/respiratory-protection/status", get(status))
        .with_state(auth.clone())
        .merge(write::routes(auth))
}

fn berlin_today() -> String {
    Utc::now()
        .with_timezone(&Berlin)
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatusQuery {
    department_id: Option<String>,
    color: Option<String>,
}

/// Nest `GET status`: READ wearers (Art. 18 excluded), redacted without EXAMINATIONS, optional color filter.
async fn status(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<StatusQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let today = berlin_today();
    let rule = write::load_rule(&auth.db.pool).await?;
    let wearer = write::wearer_ids(&auth.db.pool, &today).await?;
    if wearer.is_empty() {
        return Ok(Json(json!([])));
    }

    let persons = sqlx::query(
        r#"select p.id::text as id, p.first_name, p.last_name, p.birth_date::text as birth_date,
                  coalesce((select jsonb_agg(m.department_id::text order by m."from")
                     from masterdata.membership m
                     where m.person_id = p.id and m."from"::text <= $2
                       and (m."to" is null or m."to"::text >= $2)), '[]'::jsonb) as department_ids,
                  coalesce((select jsonb_agg(q.qualification order by q.qualification)
                     from masterdata.person_qualification q
                     where q.person_id = p.id and (q.valid_until is null or q.valid_until::text >= $2)), '[]'::jsonb) as qualifications
           from masterdata.person p
           where p.id::text = any($1)
           order by p.last_name, p.first_name"#,
    )
    .bind(&wearer)
    .bind(&today)
    .fetch_all(&auth.db.pool)
    .await?;

    let mut evidence_by: HashMap<String, Vec<FitnessEvidence>> = HashMap::new();
    let rows = sqlx::query(
        r#"select person_id, kind, date::text as date, valid_until::text as valid_until, kilojoules, passed, withdrawn,
                  examination_group, result
           from respiratory_protection.evidence
           where person_id = any($1)"#,
    )
    .bind(&wearer)
    .fetch_all(&auth.db.pool)
    .await?;
    for r in rows {
        evidence_by.entry(r.get("person_id")).or_default().push(FitnessEvidence {
            kind: r.get("kind"),
            date: r.get("date"),
            valid_until: r.get("valid_until"),
            kilojoules: r.get("kilojoules"),
            passed: r.get("passed"),
            withdrawn: r.get("withdrawn"),
            examination_group: r.get("examination_group"),
            result: r.get("result"),
        });
    }

    let filter_dept = q.department_id.as_deref().filter(|s| !s.is_empty());
    let filter_color = q.color.as_deref().filter(|s| !s.is_empty());
    let mut items = Vec::new();
    for r in persons {
        let id: String = r.get("id");
        let dept_val: Value = r.get("department_ids");
        let department_ids: Vec<String> = dept_val
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if let Some(dept) = filter_dept {
            if !department_ids.iter().any(|d| d == dept) {
                continue;
            }
        }
        if !can_for_departments(&user, READ, &department_ids) {
            continue;
        }
        let quals_val: Value = r.get("qualifications");
        let quals: Vec<String> = quals_val
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if !quals.iter().any(|q| q == QUALIFICATION_BREATHING_APPARATUS) {
            continue;
        }
        let empty = Vec::new();
        let evidence = evidence_by.get(&id).unwrap_or(&empty);
        let birth: Option<String> = r.get("birth_date");
        let (color, conditions, next_due) =
            evaluate_fitness(birth.as_deref(), &quals, evidence, &rule, &today);
        let min_kj = minimum_kilojoules(&rule, birth.as_deref(), &today);
        let mut status = json!({
            "personId": id,
            "firstName": r.get::<String, _>("first_name"),
            "lastName": r.get::<String, _>("last_name"),
            "departmentIds": department_ids.clone(),
            "color": color,
            "conditions": conditions,
            "nextDue": next_due,
            "minimumKilojoules": min_kj,
        });
        if !can_for_departments(&user, EXAMINATIONS, &department_ids) {
            let redacted = write::redact_status(json!({
                "color": status.get("color").cloned().unwrap_or(Value::Null),
                "conditions": status.get("conditions").cloned().unwrap_or(json!([])),
                "nextDue": status.get("nextDue").cloned().unwrap_or(Value::Null),
            }));
            if let Some(obj) = status.as_object_mut() {
                obj.insert("color".into(), redacted.get("color").cloned().unwrap_or(Value::Null));
                obj.insert(
                    "conditions".into(),
                    redacted.get("conditions").cloned().unwrap_or(json!([])),
                );
                obj.insert("nextDue".into(), redacted.get("nextDue").cloned().unwrap_or(Value::Null));
            }
        }
        if let Some(color) = filter_color {
            if status.get("color").and_then(Value::as_str) != Some(color) {
                continue;
            }
        }
        items.push(status);
    }

    items.sort_by(|a, b| {
        let al = format!(
            "{} {}",
            a.get("lastName").and_then(|v| v.as_str()).unwrap_or(""),
            a.get("firstName").and_then(|v| v.as_str()).unwrap_or("")
        );
        let bl = format!(
            "{} {}",
            b.get("lastName").and_then(|v| v.as_str()).unwrap_or(""),
            b.get("firstName").and_then(|v| v.as_str()).unwrap_or("")
        );
        al.cmp(&bl)
    });

    Ok(Json(json!(items)))
}

#[cfg(test)]
mod router_tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use forga_core::auth::AuthState;
    use forga_core::{Config, Db};

    /// Building the router panics when two routes overlap (e.g. a read and a write handler of one path).
    #[tokio::test]
    async fn router_builds() {
        let pool = sqlx::PgPool::connect_lazy("postgres://forga:forga@127.0.0.1:1/forga").expect("lazy pool");
        let auth = AuthState {
            db: Db { pool },
            config: Arc::new(Config {
                database_url: String::new(),
                stage: "test".into(),
                public_url: None,
                trust_proxy: None,
                secure_cookies: false,
                secret_key: None,
                setup_token: None,
                listen: String::new(),
                rust_modules: HashSet::new(),
                login_lock: false,
            }),
        };
        let _ = super::routes(auth);
    }
}
