//! Respiratory-protection HTTP routes (Phase 4 – status read API).

mod fitness;

use std::collections::HashMap;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use chrono_tz::Europe::Berlin;
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use fitness::{
    evaluate_fitness, minimum_kilojoules, FitnessEvidence, FitnessRule,
    QUALIFICATION_BREATHING_APPARATUS,
};

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/respiratory-protection/status", get(status))
        .with_state(auth)
}

fn berlin_today() -> String {
    Utc::now()
        .with_timezone(&Berlin)
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

async fn status(State(auth): State<AuthState>) -> ApiResult<Json<Value>> {
    let today = berlin_today();
    let rule = FitnessRule::default();

    let persons = sqlx::query(
        r#"select p.id, p.first_name, p.last_name, p.birth_date::text as birth_date, p.status,
                  coalesce((select jsonb_agg(m.department_id order by m."from")
                     from masterdata.membership m
                     where m.person_id = p.id and (m."to" is null or m."to" >= current_date)), '[]'::jsonb) as department_ids,
                  coalesce((select jsonb_agg(q.qualification order by q.qualification)
                     from masterdata.person_qualification q
                     where q.person_id = p.id and (q.valid_until is null or q.valid_until >= current_date)), '[]'::jsonb) as qualifications
           from masterdata.person p
           where p.status in ('active', 'probation')
           order by p.last_name, p.first_name"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;

    let wearers: Vec<_> = persons
        .into_iter()
        .filter(|r| {
            let quals: Value = r.get("qualifications");
            quals
                .as_array()
                .map(|a| {
                    a.iter()
                        .any(|v| v.as_str() == Some(QUALIFICATION_BREATHING_APPARATUS))
                })
                .unwrap_or(false)
        })
        .collect();

    let ids: Vec<String> = wearers
        .iter()
        .map(|r| r.get::<Uuid, _>("id").to_string())
        .collect();

    let mut evidence_by: HashMap<String, Vec<FitnessEvidence>> = HashMap::new();
    if !ids.is_empty() {
        let rows = sqlx::query(
            r#"select person_id, kind, date, valid_until, kilojoules, passed, withdrawn,
                      examination_group, result
               from respiratory_protection.evidence
               where person_id = any($1)"#,
        )
        .bind(&ids)
        .fetch_all(&auth.db.pool)
        .await?;
        for r in rows {
            let person_id: String = r.get("person_id");
            evidence_by.entry(person_id).or_default().push(FitnessEvidence {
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
    }

    let mut items: Vec<Value> = wearers
        .into_iter()
        .map(|r| {
            let id = r.get::<Uuid, _>("id").to_string();
            let birth: Option<String> = r.get("birth_date");
            let quals_val: Value = r.get("qualifications");
            let quals: Vec<String> = quals_val
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let empty = Vec::new();
            let evidence = evidence_by.get(&id).unwrap_or(&empty);
            let (color, conditions, next_due) =
                evaluate_fitness(birth.as_deref(), &quals, evidence, &rule, &today);
            let min_kj = minimum_kilojoules(&rule, birth.as_deref(), &today);
            let dept: Value = r.get("department_ids");
            json!({
                "personId": id,
                "firstName": r.get::<String, _>("first_name"),
                "lastName": r.get::<String, _>("last_name"),
                "departmentIds": dept,
                "color": color,
                "conditions": conditions,
                "nextDue": next_due,
                "minimumKilojoules": min_kj,
            })
        })
        .collect();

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
