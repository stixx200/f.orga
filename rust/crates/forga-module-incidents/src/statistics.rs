//! Nest `StatisticsController`: annual statistics preview, corrections, close/reopen, Excel export.

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Write};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::documents::{self, XLSX_CONTENT_TYPE};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor, HistoryEntry};
use forga_core::validate::{berlin_day_start, parse_body};
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

use crate::access::{actor, conflict};
use crate::annual_statistics::{
    check_annual_statistics, compute_annual_statistics, CasualtyIn, DepartmentIn, MemberIn, StatisticsInput,
    VehicleIn,
};

const PERMISSION: &str = "incidents.statistics";
/// Historized entity (`StatisticsYearEntity`); primary key is `year`, not `id`.
const STATISTICS_YEAR: &str = "incidents.statistics_year";
const TEMPLATE: &[u8] = include_bytes!("state-template.xlsx");

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/incidents/statistics/{year}", get(preview))
        .route("/api/incidents/statistics/{year}/corrections", put(correct))
        .route("/api/incidents/statistics/{year}/close", post(close))
        .route("/api/incidents/statistics/{year}/reopen", post(reopen))
        .route("/api/incidents/statistics/{year}/export", get(export))
        .with_state(auth)
}

async fn authorize(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    require_permission(auth, &user, PERMISSION).await?;
    Ok(user)
}

fn value_key(v: &Value) -> String {
    format!(
        "{}:{}:{}",
        v.get("question").and_then(Value::as_str).unwrap_or(""),
        v.get("column").and_then(Value::as_str).unwrap_or(""),
        v.get("value").and_then(Value::as_i64).unwrap_or(0)
    )
}

async fn preview(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(year): Path<i32>,
) -> ApiResult<Json<Value>> {
    // GET: CSRF not required (Nest safe method).
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PERMISSION).await?;
    Ok(Json(build(&auth, year).await?))
}

async fn correct(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(year): Path<i32>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers).await?;
    let actor = actor(&user);
    let body = parse_body::<Value>(body)?;
    let Some(corrections_in) = body.get("corrections").and_then(Value::as_object) else {
        return Err(ForgaError::bad_request("validation.failed").with_params(json!({ "corrections": "required" })));
    };
    let mut tx = auth.db.pool.begin().await?;
    let before = year_fields(&mut tx, year).await?;
    let stored = load_or_create_year(&mut tx, year).await?;
    if stored.get("closed_at").and_then(Value::as_str).is_some() {
        return Err(conflict("incidents.statisticsClosed", json!({})));
    }
    let mut corrections = stored
        .get("corrections")
        .cloned()
        .unwrap_or(json!({}))
        .as_object()
        .cloned()
        .unwrap_or_default();
    for (key, value) in corrections_in {
        if !is_correction_key(key) {
            return Err(ForgaError::bad_request("validation.failed").with_params(json!({ "corrections": key })));
        }
        if value.is_null() {
            corrections.remove(key);
        } else if let Some(n) = value.as_i64().filter(|n| *n >= 0) {
            corrections.insert(key.clone(), json!(n));
        } else {
            return Err(ForgaError::bad_request("validation.failed").with_params(json!({ "corrections": key })));
        }
    }
    sqlx::query(
        r#"insert into incidents.statistics_year (year, corrections, closed_at, closed_by, frozen_values, frozen_checks)
           values ($1, $2::jsonb, null, null, null, null)
           on conflict (year) do update set corrections = excluded.corrections"#,
    )
    .bind(year)
    .bind(Value::Object(corrections))
    .execute(&mut *tx)
    .await?;
    finish_statistics_year(&mut tx, &actor, year, before.as_ref()).await?;
    tx.commit().await?;
    Ok(Json(build(&auth, year).await?))
}

fn is_correction_key(key: &str) -> bool {
    let Some((q, c)) = key.split_once(':') else {
        return false;
    };
    let digits = q.strip_prefix('F').unwrap_or("");
    !digits.is_empty()
        && digits.len() <= 3
        && digits.chars().all(|ch| ch.is_ascii_digit())
        && matches!(c, "D" | "F" | "G" | "H")
}

async fn close(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(year): Path<i32>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers).await?;
    let actor = actor(&user);
    let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
    let mut tx = auth.db.pool.begin().await?;
    let before = year_fields(&mut tx, year).await?;
    let stored = load_or_create_year(&mut tx, year).await?;
    if stored.get("closed_at").and_then(Value::as_str).is_some() {
        return Err(conflict("incidents.statisticsClosed", json!({})));
    }
    let corrections = stored.get("corrections").cloned().unwrap_or(json!({}));
    let (values, checks) = compute(&auth, year, &corrections).await?;
    let failed: Vec<_> = checks
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c.get("ok") == Some(&json!(false)))
        .collect();
    if !failed.is_empty() && !force {
        return Err(conflict(
            "incidents.statisticsChecksOpen",
            json!({ "count": failed.len() }),
        ));
    }
    let now = chrono::Utc::now();
    sqlx::query(
        r#"insert into incidents.statistics_year
           (year, corrections, closed_at, closed_by, frozen_values, frozen_checks)
           values ($1, $2::jsonb, $3, $4, $5::jsonb, $6::jsonb)
           on conflict (year) do update set
             closed_at = excluded.closed_at,
             closed_by = excluded.closed_by,
             frozen_values = excluded.frozen_values,
             frozen_checks = excluded.frozen_checks"#,
    )
    .bind(year)
    .bind(&corrections)
    .bind(now)
    .bind(&user.display_name)
    .bind(&values)
    .bind(&checks)
    .execute(&mut *tx)
    .await?;
    finish_statistics_year(&mut tx, &actor, year, before.as_ref()).await?;
    tx.commit().await?;
    let open_checks: Vec<Value> = failed
        .iter()
        .filter_map(|c| c.get("code").cloned())
        .collect();
    auth.audit(
        "incidents.statistics-closed",
        json!({ "year": year, "openChecks": open_checks }),
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok(Json(build(&auth, year).await?))
}

async fn reopen(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(year): Path<i32>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers).await?;
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let before = year_fields(&mut tx, year).await?;
    sqlx::query(
        r#"insert into incidents.statistics_year (year, corrections, closed_at, closed_by, frozen_values, frozen_checks)
           values ($1, '{}'::jsonb, null, null, null, null)
           on conflict (year) do update set
             closed_at = null, closed_by = null, frozen_values = null, frozen_checks = null"#,
    )
    .bind(year)
    .execute(&mut *tx)
    .await?;
    finish_statistics_year(&mut tx, &actor, year, before.as_ref()).await?;
    tx.commit().await?;
    auth.audit(
        "incidents.statistics-reopened",
        json!({ "year": year }),
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok(Json(build(&auth, year).await?))
}

async fn export(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(year): Path<i32>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PERMISSION).await?;
    let statistics = build(&auth, year).await?;
    let values = statistics.get("values").and_then(Value::as_array).cloned().unwrap_or_default();
    let bytes = fill_template(&values)?;
    auth.audit(
        "incidents.statistics-exported",
        json!({ "year": year }),
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok(documents::file_response(
        bytes,
        XLSX_CONTENT_TYPE,
        &format!("Jahresstatistik_{year}.xlsx"),
        false,
    ))
}

async fn load_or_create_year(conn: &mut PgConnection, year: i32) -> ApiResult<Value> {
    if let Some(row) = sqlx::query(
        r#"select year, corrections, closed_at, closed_by, frozen_values, frozen_checks
           from incidents.statistics_year where year = $1"#,
    )
    .bind(year)
    .fetch_optional(&mut *conn)
    .await?
    {
        return Ok(year_row(&row));
    }
    Ok(json!({
        "year": year,
        "corrections": {},
        "closed_at": null,
        "closed_by": null,
        "frozen_values": null,
        "frozen_checks": null,
    }))
}

/// History fields of `statistics_year` (primary key `year` is skipped like Nest).
async fn year_fields(conn: &mut PgConnection, year: i32) -> ApiResult<Option<history::Fields>> {
    let row: Option<Value> =
        sqlx::query_scalar("select to_jsonb(t) from incidents.statistics_year t where t.year = $1")
            .bind(year)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(row.map(|row| history::fields_from_row(row, &[], &["year"])))
}

/// Nest `HistorySubscriber` for `StatisticsYearEntity`: `created` on first insert, `updated` (+ version bump) otherwise.
async fn finish_statistics_year(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    year: i32,
    before: Option<&history::Fields>,
) -> ApiResult<()> {
    let after = year_fields(conn, year).await?.unwrap_or_default();
    match before {
        None => {
            history::record_history(
                conn,
                actor,
                HistoryEntry {
                    entity: STATISTICS_YEAR,
                    entity_id: year.to_string(),
                    parent: None,
                    action: history::CREATED,
                    changes: history::created_changes(&after),
                },
            )
            .await?;
        }
        Some(before) => {
            if let Some(changes) = history::updated_changes(before, &after) {
                history::record_history(
                    conn,
                    actor,
                    HistoryEntry {
                        entity: STATISTICS_YEAR,
                        entity_id: year.to_string(),
                        parent: None,
                        action: history::UPDATED,
                        changes,
                    },
                )
                .await?;
                // `history::bump_version` expects an `id` column; this table keys on `year`.
                sqlx::query("update incidents.statistics_year set version = version + 1 where year = $1")
                    .bind(year)
                    .execute(&mut *conn)
                    .await?;
            }
        }
    }
    Ok(())
}

fn year_row(row: &sqlx::postgres::PgRow) -> Value {
    let closed_at: Option<chrono::DateTime<chrono::Utc>> = row.get("closed_at");
    json!({
        "year": row.get::<i32, _>("year"),
        "corrections": row.get::<Value, _>("corrections"),
        "closed_at": closed_at.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        "closed_by": row.get::<Option<String>, _>("closed_by"),
        "frozen_values": row.get::<Option<Value>, _>("frozen_values"),
        "frozen_checks": row.get::<Option<Value>, _>("frozen_checks"),
    })
}

async fn build(auth: &AuthState, year: i32) -> ApiResult<Value> {
    let stored = sqlx::query(
        r#"select year, corrections, closed_at, closed_by, frozen_values, frozen_checks
           from incidents.statistics_year where year = $1"#,
    )
    .bind(year)
    .fetch_optional(&auth.db.pool)
    .await?;
    let stored = stored.as_ref().map(year_row);
    let corrections = stored
        .as_ref()
        .and_then(|s| s.get("corrections").cloned())
        .unwrap_or(json!({}));
    let (current_values, current_checks) = compute(auth, year, &corrections).await?;
    let frozen = stored.as_ref().and_then(|s| {
        if s.get("closed_at").and_then(Value::as_str).is_some() {
            s.get("frozen_values").and_then(|v| v.as_array()).map(|values| {
                (
                    Value::Array(values.clone()),
                    s.get("frozen_checks").cloned().unwrap_or(json!([])),
                )
            })
        } else {
            None
        }
    });
    let changed_since_close = frozen.as_ref().is_some_and(|(fv, _)| {
        let frozen_keys: String = fv
            .as_array()
            .unwrap_or(&vec![])
            .iter()
            .map(value_key)
            .collect::<Vec<_>>()
            .join("|");
        let current_keys: String = current_values
            .as_array()
            .unwrap_or(&vec![])
            .iter()
            .map(value_key)
            .collect::<Vec<_>>()
            .join("|");
        frozen_keys != current_keys
    });
    let (values, checks) = frozen.unwrap_or((current_values, current_checks));
    Ok(json!({
        "year": year,
        "referenceDate": format!("{year}-12-31"),
        "closedAt": stored.as_ref().and_then(|s| s.get("closed_at").cloned()).unwrap_or(Value::Null),
        "closedBy": stored.as_ref().and_then(|s| s.get("closed_by").cloned()).unwrap_or(Value::Null),
        "changedSinceClose": changed_since_close,
        "values": values,
        "checks": checks,
    }))
}

async fn compute(auth: &AuthState, year: i32, corrections: &Value) -> ApiResult<(Value, Value)> {
    let reference_date = format!("{year}-12-31");
    let start = berlin_day_start(&format!("{year}-01-01"))?;
    let end = berlin_day_start(&format!("{}-01-01", year + 1))?;

    let departments = sqlx::query(
        r#"select id::text as id, type, special_tasks, statistics_relevant from masterdata.department"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let dept_in: Vec<DepartmentIn> = departments
        .iter()
        .map(|r| {
            let department_type: String = r.get("type");
            // Nest `Department.statisticsRelevant ?? STATISTICS_RELEVANT_TYPES.includes(type)`.
            let statistics_relevant = r
                .get::<Option<bool>, _>("statistics_relevant")
                .unwrap_or_else(|| ["operational", "youth", "veterans", "music"].contains(&department_type.as_str()));
            DepartmentIn {
            id: r.get("id"),
            department_type,
            special_tasks: r
                .get::<Value, _>("special_tasks")
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default(),
            statistics_relevant,
        }})
        .collect();
    let type_of: HashMap<String, String> = dept_in
        .iter()
        .map(|d| (d.id.clone(), d.department_type.clone()))
        .collect();

    let station_count: i64 = sqlx::query_scalar("select count(*)::bigint from masterdata.station")
        .fetch_one(&auth.db.pool)
        .await?;
    let permanently_staffed: i64 =
        sqlx::query_scalar("select count(*)::bigint from masterdata.station where permanently_staffed")
            .fetch_one(&auth.db.pool)
            .await?;

    // Counts only: restriction of processing must not change the statistics (includeRestricted).
    let member_rows = sqlx::query(
        r#"select p.id::text as id, p.status, p.gender, p.employment, p.musician, p.driver_license,
                  coalesce((select array_agg(q.qualification) from masterdata.person_qualification q
                            where q.person_id = p.id
                              and q.acquired_on <= $1::date
                              and (q.valid_until is null or q.valid_until >= $1::date)), '{}') as qualifications,
                  coalesce((select array_agg(m.department_id::text) from masterdata.membership m
                            where m.person_id = p.id
                              and m."from" <= $1::date
                              and (m."to" is null or m."to" >= $1::date)), '{}') as department_ids
           from masterdata.person p"#,
    )
    .bind(&reference_date)
    .fetch_all(&auth.db.pool)
    .await?;
    let members: Vec<MemberIn> = member_rows
        .iter()
        .map(|r| {
            let license: Value = r.get("driver_license");
            let classes = license
                .get("classes")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|c| c.get("class").and_then(Value::as_str).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            MemberIn {
                department_ids: r.get("department_ids"),
                status: r.get("status"),
                gender: r.get::<Option<String>, _>("gender").unwrap_or_default(),
                employment: r.get::<Option<String>, _>("employment").unwrap_or_else(|| "volunteer".into()),
                musician: r.get::<Option<bool>, _>("musician").unwrap_or(false),
                qualifications: r.get("qualifications"),
                driver_license_classes: classes,
            }
        })
        .collect();

    let vehicles: Vec<VehicleIn> = sqlx::query(
        r#"select statistics_category, status, commissioned_on::text as commissioned_on,
                  decommissioned_on::text as decommissioned_on
           from masterdata.vehicle"#,
    )
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .map(|r| VehicleIn {
        statistics_category: r.get("statistics_category"),
        status: r.get("status"),
        commissioned_on: r.get("commissioned_on"),
        decommissioned_on: r.get("decommissioned_on"),
    })
    .collect();

    let counted_keywords: HashSet<String> = sqlx::query_scalar(
        r#"select key from incidents.alarm_keyword where main_type is not null"#,
    )
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .collect();

    let incident_rows = sqlx::query(
        r#"select i.id, i.alarm_keyword, i.statistics,
                  exists(select 1 from incidents.report r where r.incident_id = i.id and r."primary") as has_primary
           from incidents.incident i
           where i.alarmed_at >= $1 and i.alarmed_at < $2 and not i.statistics_excluded"#,
    )
    .bind(start)
    .bind(end)
    .fetch_all(&auth.db.pool)
    .await?;

    let mut incident_stats = Vec::new();
    let mut without_statistics = 0i64;
    for row in &incident_rows {
        let keyword: String = row.get("alarm_keyword");
        if !counted_keywords.contains(&keyword) || !row.get::<bool, _>("has_primary") {
            continue;
        }
        match row.get::<Option<Value>, _>("statistics") {
            Some(s) => incident_stats.push(s),
            None => without_statistics += 1,
        }
    }

    let casualty_rows = sqlx::query(
        r#"select r.department_id, p.injured, p.killed
           from incidents.report_personnel p
           join incidents.report r on r.id = p.report_id
           join incidents.incident i on i.id = r.incident_id
           where r.alarmed_at >= $1 and r.alarmed_at < $2 and not i.statistics_excluded
             and p.person_id is not null and (p.injured or p.killed)"#,
    )
    .bind(start)
    .bind(end)
    .fetch_all(&auth.db.pool)
    .await?;
    let own_casualties: Vec<CasualtyIn> = casualty_rows
        .iter()
        .map(|r| {
            let dept: Option<String> = r.get("department_id");
            CasualtyIn {
                department_type: dept
                    .and_then(|id| type_of.get(&id).cloned())
                    .unwrap_or_else(|| "operational".into()),
                injured: r.get("injured"),
                killed: r.get("killed"),
            }
        })
        .collect();

    // Nest `TRAINING_CASUALTIES.injured(year)`: closed sessions with present injured attendance.
    let training_casualties: Vec<CasualtyIn> = sqlx::query(
        r#"select to_jsonb(s.department_ids) as department_ids
           from training.attendance a
           join training.session s on s.id = a.session_id
           where s.status = 'closed' and a.injured and a.status = 'present'
             and s.starts_at >= $1 and s.starts_at < $2"#,
    )
    .bind(start)
    .bind(end)
    .fetch_all(&auth.db.pool)
    .await
    .unwrap_or_else(forga_core::error::log_default)
    .into_iter()
    .map(|r| {
        let ids: Value = r.get("department_ids");
        let first = ids
            .as_array()
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .unwrap_or("");
        CasualtyIn {
            department_type: type_of.get(first).cloned().unwrap_or_else(|| "operational".into()),
            injured: true,
            killed: false,
        }
    })
    .collect();

    let computed = compute_annual_statistics(&StatisticsInput {
        reference_date: reference_date.clone(),
        departments: dept_in,
        station_count,
        permanently_staffed_stations: permanently_staffed,
        members,
        vehicles,
        incidents: incident_stats,
        own_casualties,
        training_casualties,
    });

    let corrections_map = corrections.as_object().cloned().unwrap_or_default();
    let mut by_key: HashMap<String, _> = computed
        .into_iter()
        .map(|v| (format!("{}:{}", v.question, v.column), v))
        .collect();
    let mut keys: HashSet<String> = by_key.keys().cloned().collect();
    keys.extend(corrections_map.keys().cloned());
    let mut values = Vec::new();
    for key in keys {
        let (question, column) = key.split_once(':').unwrap_or((&key, "D"));
        let value = by_key.remove(&key);
        let corrected = corrections_map.get(&key).and_then(Value::as_i64);
        values.push(json!({
            "question": question,
            "column": column,
            "source": value.as_ref().map(|v| v.source.as_str()).unwrap_or("manual"),
            "computed": value.as_ref().map(|v| v.value).unwrap_or(0),
            "corrected": corrected,
            "value": corrected.unwrap_or_else(|| value.as_ref().map(|v| v.value).unwrap_or(0)),
        }));
    }
    values.sort_by(|a, b| {
        let aq = a.get("question").and_then(Value::as_str).unwrap_or("");
        let bq = b.get("question").and_then(Value::as_str).unwrap_or("");
        let an = aq.trim_start_matches('F').parse::<i32>().unwrap_or(0);
        let bn = bq.trim_start_matches('F').parse::<i32>().unwrap_or(0);
        an.cmp(&bn).then(
            a.get("column")
                .and_then(Value::as_str)
                .unwrap_or("")
                .cmp(b.get("column").and_then(Value::as_str).unwrap_or("")),
        )
    });

    let lookup: HashMap<String, i64> = values
        .iter()
        .filter_map(|v| {
            Some((
                format!(
                    "{}:{}",
                    v.get("question")?.as_str()?,
                    v.get("column")?.as_str()?
                ),
                v.get("value")?.as_i64()?,
            ))
        })
        .collect();
    let get = |key: &str| *lookup.get(key).unwrap_or(&0);

    let primary_rows = sqlx::query(
        r#"select r.status from incidents.report r join incidents.incident i on i.id = r.incident_id
           where r."primary" and r.alarmed_at >= $1 and r.alarmed_at < $2 and not i.statistics_excluded"#,
    )
    .bind(start)
    .bind(end)
    .fetch_all(&auth.db.pool)
    .await?;
    let unreleased = primary_rows
        .iter()
        .filter(|r| !r.get::<String, _>("status").starts_with("released"))
        .count() as i64;

    let mut checks: Vec<Value> = check_annual_statistics(&get)
        .into_iter()
        .map(|c| json!({ "code": c.code, "ok": c.ok, "params": c.params }))
        .collect();
    checks.push(json!({
        "code": "statistics.incidentsWithoutStatistics",
        "ok": without_statistics == 0,
        "params": { "count": without_statistics },
    }));
    checks.push(json!({
        "code": "statistics.unreleasedPrimaryReports",
        "ok": unreleased == 0,
        "params": { "count": unreleased },
    }));

    Ok((Value::Array(values), Value::Array(checks)))
}

/// Fills the Nest state-portal template: empty D/F/G/H cells already exist in each F-row.
fn fill_template(values: &[Value]) -> ApiResult<Vec<u8>> {
    let mut archive = ZipArchive::new(Cursor::new(TEMPLATE)).map_err(|_| {
        ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "incidents.statisticsExportFailed")
    })?;
    let mut shared = String::new();
    archive
        .by_name("xl/sharedStrings.xml")
        .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "incidents.statisticsExportFailed"))?
        .read_to_string(&mut shared)
        .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "incidents.statisticsExportFailed"))?;
    let strings = parse_shared_strings(&shared);
    let mut sheet = String::new();
    archive
        .by_name("xl/worksheets/sheet1.xml")
        .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "incidents.statisticsExportFailed"))?
        .read_to_string(&mut sheet)
        .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "incidents.statisticsExportFailed"))?;

    let mut question_rows: HashMap<String, u32> = HashMap::new();
    for row_xml in sheet.split("<row ").skip(1) {
        let Some(r_attr) = row_xml.strip_prefix("r=\"").and_then(|s| s.split('"').next()) else {
            continue;
        };
        let Ok(row_num) = r_attr.parse::<u32>() else {
            continue;
        };
        // Cell A{n}
        let a_ref = format!("A{row_num}");
        if let Some(val) = cell_value(&sheet, &a_ref, &strings) {
            if val.starts_with('F') && val[1..].chars().all(|c| c.is_ascii_digit()) {
                question_rows.insert(val, row_num);
            }
        }
    }
    // More robust: scan all A cells via regex-like search
    question_rows.clear();
    let mut search = sheet.as_str();
    while let Some(pos) = search.find(r#"r="A"#) {
        let rest = &search[pos + 3..];
        let Some(end_quote) = rest.find('"') else { break };
        let cell_ref = &rest[..end_quote]; // e.g. A3
        let row_num: u32 = cell_ref.trim_start_matches('A').parse().unwrap_or(0);
        if let Some(val) = cell_value(&sheet, cell_ref, &strings) {
            if val.starts_with('F') && val.chars().skip(1).all(|c| c.is_ascii_digit()) {
                question_rows.insert(val, row_num);
            }
        }
        search = &rest[end_quote..];
    }

    let mut out_sheet = sheet.clone();
    for value in values {
        let question = value.get("question").and_then(Value::as_str).unwrap_or("");
        let column = value.get("column").and_then(Value::as_str).unwrap_or("");
        let number = value.get("value").and_then(Value::as_i64).unwrap_or(0);
        let Some(&row) = question_rows.get(question) else {
            continue;
        };
        let cell = format!("{column}{row}");
        out_sheet = set_cell_number(&out_sheet, &cell, number);
    }

    // Rebuild zip with replaced sheet.
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut buffer);
        let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for i in 0..archive.len() {
            let mut file = archive
                .by_index(i)
                .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "incidents.statisticsExportFailed"))?;
            let name = file.name().to_string();
            writer
                .start_file(&name, options)
                .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "incidents.statisticsExportFailed"))?;
            if name == "xl/worksheets/sheet1.xml" {
                writer
                    .write_all(out_sheet.as_bytes())
                    .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "incidents.statisticsExportFailed"))?;
            } else {
                let mut data = Vec::new();
                file.read_to_end(&mut data).map_err(|_| {
                    ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "incidents.statisticsExportFailed")
                })?;
                writer.write_all(&data).map_err(|_| {
                    ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "incidents.statisticsExportFailed")
                })?;
            }
        }
        writer
            .finish()
            .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "incidents.statisticsExportFailed"))?;
    }
    Ok(buffer.into_inner())
}

fn parse_shared_strings(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(si) = rest.find("<si>") {
        rest = &rest[si + 4..];
        let Some(end) = rest.find("</si>") else { break };
        let chunk = &rest[..end];
        let mut text = String::new();
        let mut t_rest = chunk;
        while let Some(t) = t_rest.find("<t") {
            t_rest = &t_rest[t + 2..];
            let Some(gt) = t_rest.find('>') else { break };
            t_rest = &t_rest[gt + 1..];
            let Some(close) = t_rest.find("</t>") else { break };
            text.push_str(&t_rest[..close]);
            t_rest = &t_rest[close + 4..];
        }
        out.push(text);
        rest = &rest[end + 5..];
    }
    out
}

fn cell_value(sheet: &str, cell_ref: &str, strings: &[String]) -> Option<String> {
    let needle = format!(r#"r="{cell_ref}""#);
    let pos = sheet.find(&needle)?;
    let chunk = &sheet[pos..];
    let end = chunk.find("</c>").or_else(|| chunk.find("/>"))?;
    let cell = &chunk[..end];
    let shared = cell.contains(r#"t="s""#);
    let v_start = cell.find("<v>")? + 3;
    let v_end = cell[v_start..].find("</v>")? + v_start;
    let raw = &cell[v_start..v_end];
    if shared {
        let idx: usize = raw.parse().ok()?;
        strings.get(idx).cloned()
    } else {
        Some(raw.to_string())
    }
}

fn set_cell_number(sheet: &str, cell_ref: &str, value: i64) -> String {
    let needle = format!(r#"r="{cell_ref}""#);
    let Some(pos) = sheet.find(&needle) else {
        return sheet.to_string();
    };
    let after = &sheet[pos..];
    let self_close = after.find("/>");
    let full_close = after.find("</c>");
    let (end_rel, self_closing) = match (self_close, full_close) {
        (Some(s), Some(f)) if s < f => (s + 2, true),
        (_, Some(f)) => (f + 4, false),
        (Some(s), None) => (s + 2, true),
        _ => return sheet.to_string(),
    };
    let cell = &after[..end_rel];
    // Keep style attribute if present.
    let style = cell
        .split_once(r#"s=""#)
        .and_then(|(_, rest)| rest.split('"').next())
        .map(|s| format!(r#" s="{s}""#))
        .unwrap_or_default();
    let replacement = format!(r#"r="{cell_ref}"{style}><v>{value}</v></c>"#);
    // Replace from r="…" through end of cell; keep leading `<c `.
    let c_start = sheet[..pos].rfind("<c ").unwrap_or(pos);
    let mut out = String::with_capacity(sheet.len() + 16);
    out.push_str(&sheet[..c_start]);
    out.push_str("<c ");
    out.push_str(&replacement);
    let _ = self_closing;
    out.push_str(&sheet[pos + end_rel..]);
    out
}
