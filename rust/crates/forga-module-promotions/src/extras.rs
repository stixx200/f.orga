//! Nest promotions leftovers: person tab, rule test, certificates PDF.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use forga_core::access::{can_in, forbidden, grant, Grant};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::documents::{self, Certificate, CertificatesOptions, PDF_CONTENT_TYPE};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::evaluate::{add_years, evaluate_rule, CareerFacts, Context};
use crate::{berlin_today, candidates_inner, load_settings};

const READ: &str = "promotions.read";
const DECIDE: &str = "promotions.decide";
const SETTINGS: &str = "promotions.settings.manage";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/promotions/persons/{id}", get(person))
        .route("/api/promotions/rules/test", post(test_rule))
        .route(
            "/api/promotions/lists/{id}/certificates.pdf",
            get(certificates_pdf),
        )
        .with_state(auth)
}

fn german_date(iso: &str) -> String {
    let parts: Vec<&str> = iso.split('-').collect();
    match parts.as_slice() {
        [y, m, d] => format!("{d}.{m}.{y}"),
        _ => iso.to_string(),
    }
}

fn visible_depts(user: &AuthedUser, permission: &str, department_ids: &[String]) -> bool {
    match grant(user, permission) {
        Some(Grant::Brigade) => true,
        Some(Grant::Departments(_)) => department_ids.iter().any(|d| can_in(user, permission, d)),
        None => false,
    }
}

async fn assert_not_restricted(auth: &AuthState, user: &AuthedUser, person_id: &str) -> ApiResult<()> {
    if !forga_core::privacy::is_restricted(&auth.db.pool, person_id).await?
        || AuthState::can(user, "privacy.manage")
    {
        return Ok(());
    }
    if auth.step_up_blocks(user, "privacy.manage").await? {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled));
    }
    Err(ForgaError::new(StatusCode::FORBIDDEN, "privacy.processingRestricted"))
}

async fn career_row(auth: &AuthState, person_id: &str, on: &str) -> ApiResult<(CareerFacts, Vec<String>, Option<String>, String)> {
    let row = sqlx::query(
        r#"select p.id, p.first_name, p.last_name, p.status, p.musician,
                  p.joined_on::text as joined_on, p.probation_ends_on::text as probation_ends_on,
                  coalesce((select array_agg(distinct m.department_id::text)
                     from masterdata.membership m
                     where m.person_id = p.id and (m."to" is null or m."to" >= $2::date)), '{}') as department_ids,
                  (select m.department_id::text from masterdata.membership m
                     where m.person_id = p.id and (m."to" is null or m."to" >= $2::date)
                     order by m."primary" desc, m."from" limit 1) as primary_department_id
           from masterdata.person p
           where p.id::text = $1"#,
    )
    .bind(person_id)
    .bind(on)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(ForgaError::not_found)?;

    let id: Uuid = row.get("id");
    let status: String = row.get("status");
    let department_ids: Vec<String> = row.get("department_ids");
    let primary: Option<String> = row.get("primary_department_id");

    let rank = sqlx::query(
        r#"select rank, since::text as since from masterdata.rank_assignment
           where person_id = $1 order by since desc, id desc limit 1"#,
    )
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?;

    let (rank, rank_since) = if let Some(r) = rank {
        (Some(r.get::<String, _>("rank")), Some(r.get::<String, _>("since")))
    } else if status == "probation" {
        (
            Some("probation".into()),
            row.get::<Option<String>, _>("joined_on"),
        )
    } else {
        // Nest `careerFacts`: `rankSince` falls back to `joinedOn` for a person without rank.
        (None, row.get::<Option<String>, _>("joined_on"))
    };

    let mut qualifications = std::collections::HashMap::new();
    for r in sqlx::query(
        r#"select qualification, acquired_on::text as acquired_on
           from masterdata.person_qualification
           where person_id = $1"#,
    )
    .bind(id)
    .fetch_all(&auth.db.pool)
    .await?
    {
        // Nest `careerFacts`: all entries count (also expired ones); the earliest date per key.
        let key: String = r.get("qualification");
        let acquired: String = r.get("acquired_on");
        let known = qualifications.entry(key).or_insert_with(|| acquired.clone());
        if acquired < *known {
            *known = acquired;
        }
    }

    let mut offices = Vec::new();
    for r in sqlx::query(
        r#"select office, "from"::text as "from", "to"::text as "to"
           from masterdata.office_assignment where person_id = $1"#,
    )
    .bind(id)
    .fetch_all(&auth.db.pool)
    .await?
    {
        offices.push((r.get("office"), r.get("from"), r.get("to")));
    }

    let mut rest_periods = Vec::new();
    for r in sqlx::query(
        r#"select "from"::text as "from", "to"::text as "to"
           from masterdata.rest_period where person_id = $1"#,
    )
    .bind(id)
    .fetch_all(&auth.db.pool)
    .await?
    {
        rest_periods.push((r.get("from"), r.get("to")));
    }

    let facts = CareerFacts {
        rank,
        rank_since,
        joined_on: row.get("joined_on"),
        probation_ends_on: row.get("probation_ends_on"),
        musician: row.get("musician"),
        qualifications,
        offices,
        rest_periods,
    };
    Ok((facts, department_ids, primary, status))
}

async fn population_context(auth: &AuthState, primary: Option<&str>) -> ApiResult<Context> {
    let brigade: Value = sqlx::query_scalar("select value from core.setting where section = 'brigade'")
        .fetch_optional(&auth.db.pool)
        .await?
        .unwrap_or(json!({}));
    let brigade_population = brigade.get("population").and_then(Value::as_i64);
    let dept_population: Option<i64> = if let Some(dept) = primary {
        sqlx::query_scalar("select population from masterdata.department where id::text = $1")
            .bind(dept)
            .fetch_optional(&auth.db.pool)
            .await?
            .flatten()
            .map(|p: i32| p as i64)
    } else {
        None
    };
    Ok(Context {
        population: brigade_population,
        department_population: dept_population.or(brigade_population),
    })
}

fn evaluation_json(e: &crate::evaluate::Evaluation) -> Value {
    json!({
        "rule": e.rule,
        "state": e.state,
        "metOn": e.met_on,
        "explanation": e.explanation,
        "missing": e.missing,
    })
}

async fn person(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let on = berlin_today();
    let (facts, department_ids, _, status) = career_row(&auth, &id, &on).await?;
    if !visible_depts(&user, READ, &department_ids) {
        return Err(forbidden(READ));
    }
    assert_not_restricted(&auth, &user, &id).await?;

    let settings = load_settings(&auth).await?;
    let eligible: Vec<String> = settings
        .get("eligibleStatuses")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_else(|| vec!["active".into(), "probation".into()]);
    let next = if eligible.iter().any(|s| s == &status) {
        candidates_inner(&auth, &on)
            .await?
            .into_iter()
            .find(|c| c.get("personId").and_then(Value::as_str) == Some(id.as_str()))
    } else {
        None
    };

    let lists = sqlx::query(
        r#"select id, title, status, entries from promotions.promotion_list
           order by reference_date desc"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let list_rows: Vec<Value> = lists
        .into_iter()
        .filter_map(|r| {
            let entries: Value = r.get("entries");
            let entry = entries.as_array()?.iter().find(|e| {
                e.get("personId").and_then(Value::as_str) == Some(id.as_str())
            })?;
            Some(json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "title": r.get::<String, _>("title"),
                "status": r.get::<String, _>("status"),
                "targetRank": entry.get("targetRank"),
                "decision": entry.get("decision"),
            }))
        })
        .collect();

    Ok(Json(json!({
        "rank": facts.rank,
        "rankSince": facts.rank_since,
        "next": next,
        "lists": list_rows,
    })))
}

async fn test_rule(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, SETTINGS).await?;
    let person_id = body
        .get("personId")
        .and_then(Value::as_str)
        .ok_or_else(|| ForgaError::bad_request("validation.failed"))?;
    let rule = body
        .get("rule")
        .cloned()
        .ok_or_else(|| ForgaError::bad_request("validation.failed"))?;
    let on = body
        .get("on")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(berlin_today);

    let (facts, department_ids, primary, _) = career_row(&auth, person_id, &on).await?;
    if !visible_depts(&user, READ, &department_ids) {
        return Err(ForgaError::not_found());
    }
    let settings = load_settings(&auth).await?;
    let preview_months = settings
        .get("previewMonths")
        .and_then(Value::as_f64)
        .unwrap_or(3.0);
    let until = add_years(&on, preview_months / 12.0).unwrap_or_else(|| on.clone());
    let context = population_context(&auth, primary.as_deref()).await?;
    let evaluation = evaluate_rule(&rule, &facts, &context, &on, &until);
    Ok((StatusCode::OK, Json(evaluation_json(&evaluation))))
}

#[derive(Deserialize)]
struct CertQuery {
    #[serde(rename = "personId")]
    person_id: Option<String>,
}

async fn certificates_pdf(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<CertQuery>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, DECIDE).await?;

    let row = sqlx::query(
        r#"select title, status, effective_date, decided_on, entries
           from promotions.promotion_list where id = $1"#,
    )
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(ForgaError::not_found)?;
    let status: String = row.get("status");
    if status == "draft" {
        return Err(ForgaError::conflict("promotions.notDecided"));
    }
    let entries: Value = row.get("entries");
    let promote: Vec<&Value> = entries
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|e| e.get("decision").and_then(Value::as_str) == Some("promote"))
                .filter(|e| {
                    q.person_id
                        .as_ref()
                        .map(|pid| e.get("personId").and_then(Value::as_str) == Some(pid.as_str()))
                        .unwrap_or(true)
                })
                .collect()
        })
        .unwrap_or_default();
    if promote.is_empty() {
        return Err(ForgaError::not_found());
    }

    let config = load_settings(&auth).await?;
    let certificate_text = config
        .get("certificateText")
        .and_then(Value::as_str)
        .unwrap_or("wird mit Wirkung vom {date} zum/zur {rank} befördert.")
        .to_string();
    let place = config
        .get("certificatePlace")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let signer = config
        .get("certificateSigner")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let brigade: Value = sqlx::query_scalar("select value from core.setting where section = 'brigade'")
        .fetch_optional(&auth.db.pool)
        .await?
        .unwrap_or(json!({}));
    let brigade_name = brigade
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let city = brigade.get("city").and_then(Value::as_str).unwrap_or("");
    let place = if place.is_empty() {
        city.to_string()
    } else {
        place
    };

    let ranks = sqlx::query(
        r#"select key, name from masterdata.catalog_entry where kind = 'rank'"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let rank_name = |key: &str| -> String {
        ranks
            .iter()
            .find(|r| r.get::<String, _>("key") == key)
            .and_then(|r| {
                let name: Value = r.get("name");
                name.get("de").and_then(Value::as_str).map(str::to_string)
            })
            .unwrap_or_else(|| key.to_string())
    };

    let decided_on: String = row
        .get::<Option<String>, _>("decided_on")
        .unwrap_or_else(berlin_today);
    let effective: String = row.get("effective_date");
    let place_and_date = format!("{}, den {}", place, german_date(&decided_on))
        .trim_start_matches(", ")
        .to_string();
    let title: String = row.get("title");

    let certificates: Vec<Certificate> = promote
        .into_iter()
        .map(|e| {
            let first = e.get("firstName").and_then(Value::as_str).unwrap_or("");
            let last = e.get("lastName").and_then(Value::as_str).unwrap_or("");
            let name = format!("{first} {last}").trim().to_string();
            let target = e.get("targetRank").and_then(Value::as_str).unwrap_or("");
            let text = certificate_text
                .replace("{date}", &german_date(&effective))
                .replace("{rank}", &rank_name(target))
                .replace("{name}", &name);
            Certificate {
                heading: "Urkunde".into(),
                name,
                text,
                place_and_date: place_and_date.clone(),
                signer: signer.clone(),
            }
        })
        .collect();

    let pdf = documents::render_certificates_pdf(&CertificatesOptions {
        title: format!("Urkunden {title}"),
        brigade: brigade_name,
        certificates,
    });
    Ok(documents::file_response(pdf, PDF_CONTENT_TYPE, "Urkunden.pdf", true))
}
