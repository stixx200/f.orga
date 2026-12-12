//! Promotions HTTP routes (Phase 4 – read APIs; writes in `write`).

mod audit_references;
mod evaluate;
mod export;
mod extras;
mod lists;
mod person_data;
mod write;

/// Registers promotions `describePerson` / erasure handlers.
pub fn register_person_data() {
    person_data::register_person_data();
}

/// Nest `ExportRegistry.register('promotions', …)`.
pub fn register_export() {
    export::register_export();
}

/// Nest promotions history permissions.
pub fn register_history() {
    forga_core::history_api::register_permission("promotions.promotion_list", "promotions.decide");
    forga_core::history_api::register_permission("promotions.exclusion", "promotions.exclude");
}

/// Registers promotions ListRegistry templates.
pub fn register_lists() {
    lists::register_lists();
}

/// Registers promotions audit reference resolvers.
pub fn register_audit_references() {
    audit_references::register_audit_references();
}

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::Utc;
use chrono_tz::Europe::Berlin;
use forga_core::access::{can_in, grant, is_brigade, Grant};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::ApiResult;
use forga_core::guard::{require_permission, require_user};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use evaluate::{add_years, evaluate_person, CareerFacts, Context};
use write::{list_for_user, restricted_ids};

const READ: &str = "promotions.read";
const EXCLUDE: &str = "promotions.exclude";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/promotions/lists", get(lists))
        .route("/api/promotions/lists/{id}", get(list_one))
        .route("/api/promotions/exclusions", get(exclusions))
        .route("/api/promotions/candidates", get(candidates))
        .with_state(auth.clone())
        .merge(write::routes(auth.clone()))
        .merge(extras::routes(auth))
}

pub(crate) fn berlin_today() -> String {
    Utc::now()
        .with_timezone(&Berlin)
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

/// Nest parses the section with `PromotionSettings` (zod): only the known fields of a condition stay, `active`
/// defaults to true. The rules are normalised the same way so the explanations have the same shape.
fn normalize_condition(condition: &Value) -> Value {
    let kind = condition.get("type").and_then(Value::as_str).unwrap_or("");
    let keep: &[&str] = match kind {
        "and" | "or" => &["type", "children"],
        "rank" => &["type", "ranks"],
        "years-in-rank" | "years-since-joining" | "min-interval" => &["type", "years"],
        "qualification" => &["type", "keys"],
        "probation-ended" => &["type"],
        "musician" => &["type", "value"],
        "population" => &["type", "min", "max", "scope"],
        "office" => &["type", "keys", "current", "years"],
        _ => return condition.clone(),
    };
    let mut out = serde_json::Map::new();
    for key in keep {
        match (*key, condition.get(*key)) {
            ("children", Some(Value::Array(children))) => {
                out.insert("children".into(), Value::Array(children.iter().map(normalize_condition).collect()));
            }
            (_, Some(value)) => {
                out.insert((*key).into(), value.clone());
            }
            _ => {}
        }
    }
    Value::Object(out)
}

fn normalize_rules(settings: &mut Value) {
    let Some(rules) = settings.get_mut("rules").and_then(Value::as_array_mut) else { return };
    for rule in rules {
        let Some(object) = rule.as_object_mut() else { continue };
        if let Some(condition) = object.get("condition").map(normalize_condition) {
            object.insert("condition".into(), condition);
        }
        object.entry("active").or_insert(json!(true));
    }
}

pub(crate) async fn load_settings(auth: &AuthState) -> ApiResult<Value> {
    let value: Option<Value> = sqlx::query_scalar(
        r#"select value from core.setting where section = 'promotions.general'"#,
    )
    .fetch_optional(&auth.db.pool)
    .await?;
    let mut settings = value.unwrap_or_else(|| {
        json!({
            "rules": [],
            "previewMonths": 3,
            "eligibleStatuses": ["active", "probation"],
        })
    });
    normalize_rules(&mut settings);
    Ok(settings)
}

async fn rank_order(auth: &AuthState) -> ApiResult<Vec<String>> {
    let rows = sqlx::query(
        r#"select key, sort_order, coalesce((attributes->>'level')::int, 0) as level
           from masterdata.catalog_entry
           where kind = 'rank'
           order by level, sort_order, key"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(rows.into_iter().map(|r| r.get::<String, _>("key")).collect())
}

fn visible_dept(user: &AuthedUser, department_id: Option<&str>) -> bool {
    match grant(user, READ) {
        Some(Grant::Brigade) => true,
        Some(Grant::Departments(_)) => department_id.is_some_and(|d| can_in(user, READ, d)),
        None => false,
    }
}

/// Nest `lists(user)`: counts only the entries the caller may see (Art. 18 + department).
async fn lists(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let restricted = restricted_ids(&auth.db.pool).await.unwrap_or_default();
    let rows = sqlx::query(
        r#"select id, title, reference_date, effective_date, status, entries
           from promotions.promotion_list
           order by reference_date desc, created_at desc"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let brigade = is_brigade(&user, READ);
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let entries: Value = r.get("entries");
            let arr = entries.as_array().cloned().unwrap_or_default();
            let visible: Vec<&Value> = arr
                .iter()
                .filter(|e| {
                    let pid = e.get("personId").and_then(Value::as_str);
                    if pid.is_some_and(|p| restricted.contains(p)) {
                        return false;
                    }
                    if brigade {
                        return true;
                    }
                    visible_dept(&user, e.get("departmentId").and_then(Value::as_str))
                })
                .collect();
            let promote = visible
                .iter()
                .filter(|e| e.get("decision").and_then(|v| v.as_str()) == Some("promote"))
                .count();
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "title": r.get::<String, _>("title"),
                "referenceDate": r.get::<String, _>("reference_date"),
                "effectiveDate": r.get::<String, _>("effective_date"),
                "status": r.get::<String, _>("status"),
                "promote": promote,
                "total": visible.len(),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

async fn list_one(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    Ok(Json(list_for_user(&auth, &user, id).await?))
}

/// Nest `@RequirePermissions(EXCLUDE)` + Art. 18 filter on named persons.
async fn exclusions(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, EXCLUDE).await?;
    let restricted = restricted_ids(&auth.db.pool).await.unwrap_or_default();
    let rows = sqlx::query(
        r#"select e.id, e.person_id, e."from", e.until, e.target_rank, e.reason,
                  e.created_by, e.created_at, e.version,
                  p.first_name, p.last_name
           from promotions.exclusion e
           left join masterdata.person p on p.id::text = e.person_id
           order by e."from" desc, e.id"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .filter(|r| !restricted.contains(&r.get::<String, _>("person_id")))
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "personId": r.get::<String, _>("person_id"),
                "firstName": r.get::<Option<String>, _>("first_name"),
                "lastName": r.get::<Option<String>, _>("last_name"),
                "from": r.get::<String, _>("from"),
                "until": r.get::<Option<String>, _>("until"),
                "targetRank": r.get::<Option<String>, _>("target_rank"),
                "reason": r.get::<String, _>("reason"),
                "createdBy": r.get::<String, _>("created_by"),
                "createdAt": r.get::<chrono::DateTime<Utc>, _>("created_at").to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

#[derive(Deserialize)]
struct CandidatesQuery {
    on: Option<String>,
}

/// Nest `candidates(user, on)`: READ + department visibility; exclusion details need EXCLUDE.
async fn candidates(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<CandidatesQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let on = q.on.unwrap_or_else(berlin_today);
    let sees_exclusions = AuthState::can(&user, EXCLUDE);
    let brigade = is_brigade(&user, READ);
    let mut items = candidates_inner(&auth, &on).await?;
    items.retain(|c| {
        brigade || visible_dept(&user, c.get("departmentId").and_then(Value::as_str))
    });
    if !sees_exclusions {
        for item in &mut items {
            if let Some(obj) = item.as_object_mut() {
                obj.insert("exclusion".into(), Value::Null);
            }
        }
    }
    Ok(Json(json!(items)))
}

pub(crate) async fn candidates_inner(auth: &AuthState, on: &str) -> ApiResult<Vec<Value>> {
    let settings = load_settings(auth).await?;
    let rules = settings
        .get("rules")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let preview_months = settings
        .get("previewMonths")
        .and_then(|v| v.as_f64())
        .unwrap_or(3.0);
    let eligible: Vec<String> = settings
        .get("eligibleStatuses")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_else(|| vec!["active".into(), "probation".into()]);
    let until = add_years(on, preview_months / 12.0).unwrap_or_else(|| on.to_string());
    let order = rank_order(auth).await?;

    let brigade: Option<Value> =
        sqlx::query_scalar(r#"select value from core.setting where section = 'brigade'"#)
            .fetch_optional(&auth.db.pool)
            .await?;
    let brigade_population = brigade
        .as_ref()
        .and_then(|v| v.get("population"))
        .and_then(|v| v.as_i64());

    let dept_pop: HashMap<String, Option<i32>> = sqlx::query(
        r#"select id::text as id, population from masterdata.department"#,
    )
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .map(|r| (r.get("id"), r.get("population")))
    .collect();

    // Nest `persons.careers()` uses `notRestricted()` — only while privacy is active.
    let not_restricted = forga_core::privacy::not_restricted_sql(&auth.db.pool, "p.id::text").await;
    let persons_sql = format!(
        r#"select p.id, p.first_name, p.last_name, p.status, p.musician,
                  p.joined_on::text as joined_on, p.probation_ends_on::text as probation_ends_on,
                  (select m.department_id::text from masterdata.membership m
                     where m.person_id = p.id and (m."to" is null or m."to" >= $1::date)
                     order by m."primary" desc, m."from" limit 1) as primary_department_id
           from masterdata.person p
           where p.status = any($2)
             {not_restricted}"#
    );
    let persons = sqlx::query(sqlx::AssertSqlSafe(persons_sql.as_str()))
        .bind(on)
        .bind(&eligible)
        .fetch_all(&auth.db.pool)
        .await?;

    let ids: Vec<Uuid> = persons.iter().map(|r| r.get("id")).collect();
    let mut ranks: HashMap<Uuid, (String, String)> = HashMap::new();
    let mut quals: HashMap<Uuid, HashMap<String, String>> = HashMap::new();
    let mut offices: HashMap<Uuid, Vec<(String, String, Option<String>)>> = HashMap::new();
    let mut rests: HashMap<Uuid, Vec<(String, Option<String>)>> = HashMap::new();
    let mut exclusions: HashMap<String, Vec<(Option<String>, String, Option<String>, String, Uuid)>> =
        HashMap::new();

    if !ids.is_empty() {
        for r in sqlx::query(
            r#"select distinct on (person_id) person_id, rank, since::text as since
               from masterdata.rank_assignment
               where person_id = any($1)
               order by person_id, since desc, id desc"#,
        )
        .bind(&ids)
        .fetch_all(&auth.db.pool)
        .await?
        {
            ranks.insert(r.get("person_id"), (r.get("rank"), r.get("since")));
        }
        for r in sqlx::query(
            r#"select person_id, qualification, acquired_on::text as acquired_on
               from masterdata.person_qualification
               where person_id = any($1)"#,
        )
        .bind(&ids)
        .fetch_all(&auth.db.pool)
        .await?
        {
            let pid: Uuid = r.get("person_id");
            let q: String = r.get("qualification");
            let acquired: String = r.get("acquired_on");
            // Nest `careerFacts`: all entries count (also expired ones); the earliest date per key.
            let known = quals.entry(pid).or_default().entry(q).or_insert_with(|| acquired.clone());
            if acquired < *known {
                *known = acquired;
            }
        }
        for r in sqlx::query(
            r#"select person_id, office, "from"::text as "from", "to"::text as "to"
               from masterdata.office_assignment where person_id = any($1)"#,
        )
        .bind(&ids)
        .fetch_all(&auth.db.pool)
        .await?
        {
            offices.entry(r.get("person_id")).or_default().push((
                r.get("office"),
                r.get("from"),
                r.get("to"),
            ));
        }
        for r in sqlx::query(
            r#"select person_id, "from"::text as "from", "to"::text as "to"
               from masterdata.rest_period where person_id = any($1)"#,
        )
        .bind(&ids)
        .fetch_all(&auth.db.pool)
        .await?
        {
            rests
                .entry(r.get("person_id"))
                .or_default()
                .push((r.get("from"), r.get("to")));
        }
        for r in sqlx::query(
            r#"select id, person_id, target_rank, reason, "from", until
               from promotions.exclusion
               where "from" <= $1 and (until is null or until >= $1)"#,
        )
        .bind(on)
        .fetch_all(&auth.db.pool)
        .await?
        {
            let pid: String = r.get("person_id");
            exclusions.entry(pid).or_default().push((
                r.get("target_rank"),
                r.get("reason"),
                r.get("until"),
                r.get("from"),
                r.get("id"),
            ));
        }
    }

    let mut out = Vec::new();
    for r in persons {
        let id: Uuid = r.get("id");
        let id_str = id.to_string();
        let status: String = r.get("status");
        let (rank, rank_since) = ranks.get(&id).cloned().unwrap_or_else(|| {
            if status == "probation" {
                ("probation".into(), r.get::<Option<String>, _>("joined_on").unwrap_or_default())
            } else {
                (String::new(), String::new())
            }
        });
        let rank_opt = if rank.is_empty() { None } else { Some(rank.clone()) };
        let facts = CareerFacts {
            rank: rank_opt.clone().or_else(|| {
                if status == "probation" {
                    Some("probation".into())
                } else {
                    None
                }
            }),
            // Nest `careerFacts`: `last?.since ?? career.joinedOn` (also for a person without rank).
            rank_since: if rank_since.is_empty() {
                r.get::<Option<String>, _>("joined_on")
            } else {
                Some(rank_since.clone())
            },
            joined_on: r.get("joined_on"),
            probation_ends_on: r.get("probation_ends_on"),
            musician: r.get("musician"),
            qualifications: quals.get(&id).cloned().unwrap_or_default(),
            offices: offices.get(&id).cloned().unwrap_or_default(),
            rest_periods: rests.get(&id).cloned().unwrap_or_default(),
        };
        let primary: Option<String> = r.get("primary_department_id");
        let dept_population = primary
            .as_ref()
            .and_then(|d| dept_pop.get(d).copied().flatten())
            .map(|p| p as i64);
        let context = Context {
            population: brigade_population,
            department_population: dept_population.or(brigade_population),
        };
        let evaluation = evaluate_person(&facts, &rules, &context, on, &until, &order);
        let target_rank = evaluation
            .as_ref()
            .and_then(|e| e.rule.get("rank").and_then(|v| v.as_str()).map(str::to_string));
        let exclusion = exclusions.get(&id_str).and_then(|list| {
            list.iter().find(|(tr, _, _, _, _)| {
                tr.as_ref().map(|t| Some(t.as_str()) == target_rank.as_deref()).unwrap_or(true)
                    || tr.is_none()
            })
        });
        let rule_state = evaluation
            .as_ref()
            .map(|e| e.state.clone())
            .unwrap_or_else(|| "missing".into());
        let state = if exclusion.is_some() {
            "excluded".to_string()
        } else {
            rule_state.clone()
        };
        let exclusion_dto = exclusion.map(|(tr, reason, until, from, eid)| {
            json!({
                "id": eid.to_string(),
                "personId": id_str,
                "firstName": r.get::<String, _>("first_name"),
                "lastName": r.get::<String, _>("last_name"),
                "from": from,
                "until": until,
                "targetRank": tr,
                "reason": reason,
            })
        });
        out.push(json!({
            "personId": id_str,
            "firstName": r.get::<String, _>("first_name"),
            "lastName": r.get::<String, _>("last_name"),
            "departmentId": primary,
            "rank": facts.rank,
            "rankSince": facts.rank_since,
            "targetRank": target_rank,
            "ruleKey": evaluation.as_ref().and_then(|e| e.rule.get("key").and_then(|v| v.as_str()).map(str::to_string)),
            "state": state,
            "ruleState": rule_state,
            "metOn": evaluation.as_ref().and_then(|e| e.met_on.clone()),
            "missing": evaluation.as_ref().map(|e| json!(e.missing)).unwrap_or_else(|| json!([])),
            "explanation": evaluation.as_ref().map(|e| e.explanation.clone()),
            "exclusion": exclusion_dto,
        }));
    }
    out.sort_by(|a, b| {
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
    Ok(out)
}
