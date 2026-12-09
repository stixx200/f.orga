//! Driving licence checks (Nest `DriverLicensesController` / `DriverLicensesService`).

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use axum_extra::extract::CookieJar;
use forga_core::auth::AuthState;
use forga_core::crypto::server_key;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{
    bump_version, load_fields, record_created, record_created_skipping, record_updated, HistoryActor,
    HistoryParent,
};
use forga_core::validate::berlin_today;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{json, Map, Value};
use sha2::Sha256;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::common::{
    audit, bad_request, conflict, not_found, table_exists, Scope, LICENSES_CHECK, PERSONS_READ, PERSONS_SELF,
};
use crate::form::open;
use crate::persons_write::{
    add_days, add_months, assert_readable, can_person, day, denied, departments_of, primary_department,
    read_driver_license, MembershipRow, PersonState,
};

type HmacSha256 = Hmac<Sha256>;

const PERSON_TABLE: &str = "masterdata.person";
const CHECK_TABLE: &str = "masterdata.driver_license_check";
const REQUEST_TABLE: &str = "masterdata.driver_license_request";
const TOKEN_TABLE: &str = "masterdata.driver_license_token";
const CHECK_RENAMES: &[(&str, &str)] = &[("personId", "person"), ("checkedById", "checkedBy")];
const REQUEST_RENAMES: &[(&str, &str)] = &[("personId", "person")];
const TOKEN_RENAMES: &[(&str, &str)] = &[("personId", "person")];
const TOKEN_HIDDEN: &[&str] = &["codeHash"];

fn person_parent(person: Uuid) -> HistoryParent {
    HistoryParent::new(PERSON_TABLE, person)
}

pub(crate) fn normalize_rfid(value: &str) -> String {
    value
        .chars()
        .filter(|c| !matches!(c, ' ' | ':' | '-'))
        .flat_map(|c| c.to_uppercase())
        .collect()
}

/// Nest `tokenHash`: HKDF-SHA256 of the server key → HMAC of the normalised sticker ID.
pub(crate) fn token_hash(code: &str, secret: Option<&str>) -> Option<String> {
    let key = server_key(secret)?;
    // Node `hkdfSync('sha256', ikm, Buffer.alloc(0), info, 32)`: empty salt → HashLen zero bytes.
    let mut extract = HmacSha256::new_from_slice(&[0u8; 32]).ok()?;
    extract.update(&key);
    let prk = extract.finalize().into_bytes();
    let info = b"forga.masterdata.driver-license-token";
    let mut expand = HmacSha256::new_from_slice(&prk).ok()?;
    expand.update(info);
    expand.update(&[1u8]);
    let okm = expand.finalize().into_bytes();
    let mut mac = HmacSha256::new_from_slice(&okm[..32]).ok()?;
    mac.update(normalize_rfid(code).as_bytes());
    Some(hex::encode(mac.finalize().into_bytes()))
}

pub(crate) struct LicenseSettings {
    pub mode: String,
    pub interval_months: i32,
    pub monitored_classes: Vec<String>,
    pub driver_qualifications: Vec<String>,
    pub lead_days: i64,
    pub self_check: bool,
    pub in_person_every_months: i32,
}

pub(crate) async fn settings(pool: &PgPool) -> ApiResult<LicenseSettings> {
    let value: Value = sqlx::query_scalar(r#"select value from core.setting where section = 'masterdata.driverLicense'"#)
        .fetch_optional(pool)
        .await?
        .unwrap_or_else(|| json!({}));
    let arr = |key: &str, defaults: &[&str]| -> Vec<String> {
        value
            .get(key)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_uppercase()))
                    .collect()
            })
            .unwrap_or_else(|| defaults.iter().map(|s| (*s).to_string()).collect())
    };
    Ok(LicenseSettings {
        mode: value.get("mode").and_then(Value::as_str).unwrap_or("on-occasion").to_string(),
        interval_months: value.get("intervalMonths").and_then(Value::as_i64).unwrap_or(6) as i32,
        monitored_classes: arr("monitoredClasses", &["C1", "C1E", "C", "CE"]),
        driver_qualifications: value
            .get("driverQualifications")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_else(|| vec!["machinist".into()]),
        lead_days: value.get("leadDays").and_then(Value::as_i64).unwrap_or(30),
        self_check: value.get("selfCheck").and_then(Value::as_bool).unwrap_or(false),
        in_person_every_months: value.get("inPersonEveryMonths").and_then(Value::as_i64).unwrap_or(12) as i32,
    })
}

fn self_check_enabled(s: &LicenseSettings) -> bool {
    s.mode == "periodic" && s.self_check
}

pub(crate) async fn valid_qualifications(pool: &PgPool, person_id: Uuid, as_of: &str) -> ApiResult<Vec<String>> {
    let rows: Vec<String> = sqlx::query_scalar(
        r#"select distinct qualification from masterdata.person_qualification
           where person_id = $1 and acquired_on::text <= $2
             and (valid_until is null or valid_until::text >= $2)
           order by 1"#,
    )
    .bind(person_id)
    .bind(as_of)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub(crate) struct LicenseStatus {
    pub monitored: bool,
    pub dues: Vec<Value>,
    pub state: Option<&'static str>,
    pub next_expiry: Option<Value>,
    /// Latest date for the original in the periodic mode with self-checks.
    pub in_person_due_on: Option<String>,
    /// `off`, `allowed` or `in-person` (Nest `LicenseSelfCheckState`).
    pub self_check: &'static str,
}

pub(crate) fn license_status(
    status: &str,
    license: &Value,
    qualifications: &[String],
    checks: &[(String, String, bool)],
    open_requests: &[String],
    settings: &LicenseSettings,
    as_of: &str,
) -> LicenseStatus {
    let classes = license.get("classes").and_then(Value::as_array).cloned().unwrap_or_default();
    let monitored_classes: Vec<&Value> = classes
        .iter()
        .filter(|c| {
            c.get("class")
                .and_then(Value::as_str)
                .map(|cl| settings.monitored_classes.iter().any(|m| m == &cl.to_uppercase()))
                .unwrap_or(false)
        })
        .collect();
    let monitored = (status == "probation" || status == "active")
        && (!monitored_classes.is_empty() || qualifications.iter().any(|q| settings.driver_qualifications.contains(q)));

    let mut groups: Map<String, Value> = Map::new();
    for c in &monitored_classes {
        if let (Some(expires), Some(class)) = (c.get("expiresOn").and_then(Value::as_str), c.get("class").and_then(Value::as_str)) {
            let entry = groups.entry(expires.to_string()).or_insert_with(|| json!([]));
            if let Some(arr) = entry.as_array_mut() {
                arr.push(json!(class));
            }
        }
    }
    let mut expiries: Vec<(String, Vec<String>)> = groups
        .into_iter()
        .map(|(due, classes)| {
            (
                due,
                classes
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                    .unwrap_or_default(),
            )
        })
        .collect();
    expiries.sort_by(|a, b| a.0.cmp(&b.0));
    let next_expiry = expiries.first().map(|(due, classes)| json!({ "dueOn": due, "classes": classes }));

    let valid: Vec<&(String, String, bool)> = checks.iter().filter(|(_, _, c)| !c).collect();
    let last_any = valid.iter().map(|(d, _, _)| d.as_str()).max().map(str::to_string);
    let last_in_person = valid
        .iter()
        .filter(|(_, m, _)| *m == "in-person")
        .map(|(d, _, _)| d.as_str())
        .max()
        .map(str::to_string);
    let periodic = settings.mode == "periodic";
    let self_checks = self_check_enabled(settings);

    let mut dues = Vec::new();
    let in_person_due_on = if self_checks {
        last_in_person.as_deref().and_then(|d| add_months(d, settings.in_person_every_months))
    } else {
        None
    };
    if monitored {
        if last_in_person.is_none() {
            dues.push(json!({ "kind": "driver-license-first-check", "dueOn": as_of, "classes": [], "inPerson": true }));
        }
        for (due, classes) in &expiries {
            dues.push(json!({ "kind": "driver-license-class-expires", "dueOn": due, "classes": classes, "inPerson": true }));
        }
        for due in open_requests {
            dues.push(json!({ "kind": "driver-license-request", "dueOn": due, "classes": [], "inPerson": true }));
        }
        if periodic {
            if let Some(last) = &last_any {
                if let Some(due) = add_months(last, settings.interval_months) {
                    dues.push(json!({ "kind": "driver-license-check-due", "dueOn": due, "classes": [], "inPerson": false }));
                }
            }
        }
        if let Some(due) = &in_person_due_on {
            dues.push(json!({ "kind": "driver-license-in-person-due", "dueOn": due, "classes": [], "inPerson": true }));
        }
    }
    dues.sort_by(|a, b| {
        a.get("dueOn")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("dueOn").and_then(Value::as_str).unwrap_or(""))
    });

    let state = if !monitored {
        None
    } else if classes.is_empty() {
        Some("classes-missing")
    } else if dues.iter().any(|d| d.get("dueOn").and_then(Value::as_str).is_some_and(|due| due < as_of)) {
        Some("overdue")
    } else if !open_requests.is_empty() {
        Some("requested")
    } else if last_in_person.is_none() {
        Some("first-check-missing")
    } else if dues.iter().any(|d| {
        d.get("dueOn")
            .and_then(Value::as_str)
            .and_then(|due| add_days(as_of, settings.lead_days).map(|lead| due <= lead.as_str()))
            .unwrap_or(false)
    }) {
        Some("due")
    } else {
        Some("checked")
    };

    // The original is due: no first check, an open request, or another deadline with the original reached.
    let next_expiry_reached = expiries.first().is_some_and(|(due, _)| due.as_str() <= as_of);
    let original_due = last_in_person.is_none()
        || !open_requests.is_empty()
        || dues.iter().any(|d| {
            d.get("inPerson") == Some(&json!(true))
                && d.get("dueOn").and_then(Value::as_str).is_some_and(|due| due <= as_of)
        })
        || in_person_due_on.as_deref().is_some_and(|due| due <= as_of)
        || next_expiry_reached;
    let self_check = if !self_checks {
        "off"
    } else if original_due {
        "in-person"
    } else {
        "allowed"
    };

    LicenseStatus {
        monitored,
        dues,
        state,
        next_expiry,
        in_person_due_on,
        self_check,
    }
}

pub(crate) async fn load_checks(pool: &PgPool, person_id: Uuid) -> ApiResult<Vec<sqlx::postgres::PgRow>> {
    Ok(sqlx::query(
        r#"select c.id, c.checked_on::text as checked_on, c.method, c.checked_by_id, c.original_presented,
                  c.classes, c.self_declaration, c.device, c.request_id, c.note,
                  c.recorded_at, c.cancelled_at, c.cancelled_by, c.cancel_reason,
                  p.first_name as by_first, p.last_name as by_last
           from masterdata.driver_license_check c
           left join masterdata.person p on p.id = c.checked_by_id
           where c.person_id = $1
           order by c.checked_on desc, c.recorded_at desc"#,
    )
    .bind(person_id)
    .fetch_all(pool)
    .await?)
}

pub(crate) fn check_tuple(rows: &[sqlx::postgres::PgRow]) -> Vec<(String, String, bool)> {
    rows.iter()
        .map(|r| {
            (
                r.get::<String, _>("checked_on"),
                r.get::<String, _>("method"),
                r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("cancelled_at").is_some(),
            )
        })
        .collect()
}

fn last_check_json(rows: &[sqlx::postgres::PgRow], method: Option<&str>, first: bool) -> Value {
    let mut valid: Vec<&sqlx::postgres::PgRow> = rows
        .iter()
        .filter(|r| {
            r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("cancelled_at").is_none()
                && method.map_or(true, |m| r.get::<String, _>("method") == m)
        })
        .collect();
    valid.sort_by(|a, b| {
        a.get::<String, _>("checked_on")
            .cmp(&b.get::<String, _>("checked_on"))
            .then_with(|| {
                a.get::<chrono::DateTime<chrono::Utc>, _>("recorded_at")
                    .cmp(&b.get::<chrono::DateTime<chrono::Utc>, _>("recorded_at"))
            })
    });
    let check = if first { valid.first() } else { valid.last() };
    match check {
        Some(c) => {
            let by = match (
                c.get::<Option<String>, _>("by_first"),
                c.get::<Option<String>, _>("by_last"),
            ) {
                (Some(f), Some(l)) => Some(format!("{f} {l}")),
                _ => None,
            };
            json!({
                "checkedOn": c.get::<String, _>("checked_on"),
                "method": c.get::<String, _>("method"),
                "checkedBy": by,
            })
        }
        None => Value::Null,
    }
}

async fn person_for_license(
    auth: &AuthState,
    user: &forga_core::auth::AuthedUser,
    id: Uuid,
    permission: Option<&str>,
) -> ApiResult<(PersonState, Value, String, String)> {
    let scope = Scope::load(&auth.db.pool, user).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let row = sqlx::query(
        r#"select status, birth_date::text as birth_date, joined_on::text as joined_on, version,
                  first_name, last_name, driver_license, anonymized_at
           from masterdata.person where id = $1"#,
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(not_found)?;
    let memberships = sqlx::query(
        r#"select department_id, "from"::text as "from", "to"::text as "to", "primary"
           from masterdata.membership where person_id = $1"#,
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let person = PersonState {
        status: row.get("status"),
        birth_date: row.get("birth_date"),
        joined_on: row.get("joined_on"),
        version: row.get("version"),
        memberships: memberships
            .iter()
            .map(|m| MembershipRow {
                department_id: m.get("department_id"),
                from: m.get("from"),
                to: m.get("to"),
                primary: m.get("primary"),
            })
            .collect(),
    };
    let visible = can_person(&scope, PERSONS_READ, &person) || can_person(&scope, LICENSES_CHECK, &person);
    if !visible {
        return Err(not_found());
    }
    assert_readable(auth, user, id).await?;
    if let Some(permission) = permission {
        if !can_person(&scope, permission, &person) {
            return Err(denied(auth, user, permission).await);
        }
    }
    Ok((
        person,
        row.get("driver_license"),
        row.get("first_name"),
        row.get("last_name"),
    ))
}

async fn file_dto(auth: &AuthState, user: &forga_core::auth::AuthedUser, id: Uuid) -> ApiResult<Value> {
    let (person, license_raw, first_name, last_name) = person_for_license(auth, user, id, None).await?;
    let scope = Scope::load(&auth.db.pool, user).await?;
    let can_check = can_person(&scope, LICENSES_CHECK, &person);
    let settings = settings(&auth.db.pool).await?;
    let license = read_driver_license(&license_raw);
    let as_of = berlin_today();
    let quals = valid_qualifications(&auth.db.pool, id, &as_of).await?;
    let checks = load_checks(&auth.db.pool, id).await?;
    let open_requests: Vec<String> = sqlx::query_scalar(
        r#"select due_on::text from masterdata.driver_license_request
           where person_id = $1 and completed_by_check_id is null and withdrawn_at is null
           order by due_on"#,
    )
    .bind(id)
    .fetch_all(&auth.db.pool)
    .await?;
    let status = license_status(
        &person.status,
        &license,
        &quals,
        &check_tuple(&checks),
        &open_requests,
        &settings,
        &as_of,
    );
    let first_id = checks
        .iter()
        .filter(|r| {
            r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("cancelled_at").is_none()
                && r.get::<String, _>("method") == "in-person"
        })
        .min_by_key(|r| r.get::<String, _>("checked_on"))
        .map(|r| r.get::<Uuid, _>("id"));

    let requests = sqlx::query(
        r#"select id, reason, due_on::text as due_on, requested_at, requested_by,
                  completed_by_check_id, withdrawn_at, withdraw_reason
           from masterdata.driver_license_request where person_id = $1
           order by requested_at desc"#,
    )
    .bind(id)
    .fetch_all(&auth.db.pool)
    .await?;
    let tokens = if can_check {
        sqlx::query(
            r#"select id, kind, suffix, registered_at, registered_by, revoked_at, revoked_by, revoke_reason
               from masterdata.driver_license_token where person_id = $1
               order by registered_at desc"#,
        )
        .bind(id)
        .fetch_all(&auth.db.pool)
        .await?
    } else {
        vec![]
    };

    let check_dtos: Vec<Value> = checks
        .iter()
        .map(|c| {
            let by = match (
                c.get::<Option<Uuid>, _>("checked_by_id"),
                c.get::<Option<String>, _>("by_first"),
                c.get::<Option<String>, _>("by_last"),
            ) {
                (Some(id), Some(f), Some(l)) => json!({ "id": id.to_string(), "name": format!("{f} {l}") }),
                _ => Value::Null,
            };
            json!({
                "id": c.get::<Uuid, _>("id").to_string(),
                "checkedOn": c.get::<String, _>("checked_on"),
                "method": c.get::<String, _>("method"),
                "checkedBy": by,
                "originalPresented": c.get::<bool, _>("original_presented"),
                "classes": c.get::<Value, _>("classes"),
                "selfDeclaration": c.get::<String, _>("self_declaration"),
                "device": c.get::<String, _>("device"),
                "requestId": c.get::<Option<String>, _>("request_id"),
                "first": Some(c.get::<Uuid, _>("id")) == first_id,
                "note": c.get::<String, _>("note"),
                "recordedAt": c.get::<chrono::DateTime<chrono::Utc>, _>("recorded_at")
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "cancelledAt": c.get::<Option<chrono::DateTime<chrono::Utc>>, _>("cancelled_at")
                    .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                "cancelledBy": c.get::<Option<String>, _>("cancelled_by"),
                "cancelReason": c.get::<Option<String>, _>("cancel_reason"),
            })
        })
        .collect();

    Ok(json!({
        "person": {
            "id": id.to_string(),
            "firstName": first_name,
            "lastName": last_name,
            "status": person.status,
            "departmentIds": departments_of(&person),
        },
        "license": license,
        "mode": settings.mode,
        "selfCheck": self_check_enabled(&settings),
        "monitored": status.monitored,
        "state": status.state,
        "dues": status.dues,
        "firstCheck": last_check_json(&checks, Some("in-person"), true),
        "lastCheck": last_check_json(&checks, None, false),
        "checks": check_dtos,
        "requests": requests.iter().map(|r| json!({
            "id": r.get::<Uuid, _>("id").to_string(),
            "reason": if can_check { r.get::<String, _>("reason") } else { String::new() },
            "dueOn": r.get::<String, _>("due_on"),
            "requestedAt": r.get::<chrono::DateTime<chrono::Utc>, _>("requested_at")
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "requestedBy": r.get::<String, _>("requested_by"),
            "completedByCheckId": r.get::<Option<String>, _>("completed_by_check_id"),
            "withdrawnAt": r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("withdrawn_at")
                .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
            "withdrawReason": if can_check { r.get::<Option<String>, _>("withdraw_reason") } else { None },
        })).collect::<Vec<_>>(),
        "tokens": tokens.iter().map(|t| json!({
            "id": t.get::<Uuid, _>("id").to_string(),
            "kind": t.get::<String, _>("kind"),
            "suffix": t.get::<String, _>("suffix"),
            "registeredAt": t.get::<chrono::DateTime<chrono::Utc>, _>("registered_at")
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "registeredBy": t.get::<String, _>("registered_by"),
            "revokedAt": t.get::<Option<chrono::DateTime<chrono::Utc>>, _>("revoked_at")
                .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
            "revokedBy": t.get::<Option<String>, _>("revoked_by"),
            "revokeReason": t.get::<Option<String>, _>("revoke_reason"),
        })).collect::<Vec<_>>(),
        "canCheck": can_check,
    }))
}

async fn refresh_last_check_conn(conn: &mut PgConnection, person_id: Uuid, mut license: Value) -> ApiResult<Value> {
    let last = sqlx::query(
        r#"select checked_on::text as checked_on, method from masterdata.driver_license_check
           where person_id = $1 and cancelled_at is null
           order by checked_on desc, recorded_at desc limit 1"#,
    )
    .bind(person_id)
    .fetch_optional(&mut *conn)
    .await?;
    let legacy = license.get("legacyCheckedOn").and_then(Value::as_str).map(str::to_string);
    let last_on = last.as_ref().map(|r| r.get::<String, _>("checked_on"));
    let (checked_on, method) = match (&legacy, &last_on) {
        (Some(l), Some(c)) if l.as_str() > c.as_str() => (Some(l.clone()), Some("legacy".to_string())),
        (Some(l), None) => (Some(l.clone()), Some("legacy".to_string())),
        (_, Some(_)) => (
            last_on.clone(),
            last.map(|r| r.get::<String, _>("method")),
        ),
        _ => (None, None),
    };
    if let Some(obj) = license.as_object_mut() {
        obj.insert("lastCheckedOn".into(), json!(checked_on));
        obj.insert("lastCheckMethod".into(), json!(method));
    }
    Ok(license)
}

/// `GET /api/masterdata/driver-licenses`
pub async fn overview(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, LICENSES_CHECK).await?;
    let settings = settings(&auth.db.pool).await?;
    let as_of = berlin_today();
    let persons = sqlx::query(
        r#"select id, first_name, last_name, status, driver_license
           from masterdata.person where status in ('probation', 'active')"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let mut rows = Vec::new();
    for p in persons {
        let id: Uuid = p.get("id");
        let Ok((person, _, _, _)) = person_for_license(&auth, &user, id, Some(LICENSES_CHECK)).await else {
            continue;
        };
        let license = read_driver_license(&p.get::<Value, _>("driver_license"));
        let quals = valid_qualifications(&auth.db.pool, id, &as_of).await?;
        let checks = load_checks(&auth.db.pool, id).await?;
        let open_requests: Vec<String> = sqlx::query_scalar(
            r#"select due_on::text from masterdata.driver_license_request
               where person_id = $1 and completed_by_check_id is null and withdrawn_at is null
               order by due_on"#,
        )
        .bind(id)
        .fetch_all(&auth.db.pool)
        .await?;
        let status = license_status(
            &person.status,
            &license,
            &quals,
            &check_tuple(&checks),
            &open_requests,
            &settings,
            &as_of,
        );
        if !status.monitored || status.state.is_none() {
            continue;
        }
        let token: bool = sqlx::query_scalar(
            r#"select exists(select 1 from masterdata.driver_license_token
                             where person_id = $1 and revoked_at is null)"#,
        )
        .bind(id)
        .fetch_one(&auth.db.pool)
        .await?;
        let document_expired = license
            .get("documentExpiresOn")
            .and_then(Value::as_str)
            .is_some_and(|d| d < as_of.as_str());
        rows.push(json!({
            "personId": id.to_string(),
            "firstName": p.get::<String, _>("first_name"),
            "lastName": p.get::<String, _>("last_name"),
            "primaryDepartmentId": primary_department(&person).map(|d| d.to_string()),
            "departmentIds": departments_of(&person),
            "classes": license.get("classes").cloned().unwrap_or(json!([])),
            "nextExpiry": status.next_expiry,
            "lastCheck": last_check_json(&checks, None, false),
            "token": token,
            "state": status.state,
            "dueOn": status.dues.first().and_then(|d| d.get("dueOn").cloned()).unwrap_or(Value::Null),
            "requestDueOn": open_requests.first().cloned(),
            "expiryToVerify": license.get("expiryToVerify").cloned().unwrap_or(json!(false)),
            "documentExpired": document_expired,
        }));
    }
    Ok(Json(json!({
        "mode": settings.mode,
        "leadDays": settings.lead_days,
        "monitoredClasses": settings.monitored_classes,
        "driverQualifications": settings.driver_qualifications,
        "rows": rows,
    })))
}

/// `GET /api/masterdata/me/driver-license`
pub async fn mine(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PERSONS_SELF).await?;
    let id = user
        .person_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "masterdata.noPerson"))?;
    let row = sqlx::query(r#"select status, driver_license from masterdata.person where id = $1"#)
        .bind(id)
        .fetch_optional(&auth.db.pool)
        .await?
        .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "masterdata.noPerson"))?;
    let settings = settings(&auth.db.pool).await?;
    let license = read_driver_license(&row.get::<Value, _>("driver_license"));
    let as_of = berlin_today();
    let quals = valid_qualifications(&auth.db.pool, id, &as_of).await?;
    let checks = load_checks(&auth.db.pool, id).await?;
    let open_requests: Vec<String> = sqlx::query_scalar(
        r#"select due_on::text from masterdata.driver_license_request
           where person_id = $1 and completed_by_check_id is null and withdrawn_at is null
           order by due_on"#,
    )
    .bind(id)
    .fetch_all(&auth.db.pool)
    .await?;
    let status = license_status(
        &row.get::<String, _>("status"),
        &license,
        &quals,
        &check_tuple(&checks),
        &open_requests,
        &settings,
        &as_of,
    );
    Ok(Json(json!({
        "license": license,
        "mode": settings.mode,
        "monitored": status.monitored,
        "state": status.state,
        "lastCheck": last_check_json(&checks, None, false),
        "next": status.dues.first().cloned().unwrap_or(Value::Null),
    })))
}

/// `GET /api/masterdata/persons/{id}/driver-license`
pub async fn file(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    Ok(Json(file_dto(&auth, &user, id).await?))
}

/// `POST /api/masterdata/persons/{id}/driver-license/checks`
pub async fn record_check(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, LICENSES_CHECK).await?;
    let mut f = open(&body)?;
    let checked_on = f.date("checkedOn");
    let checked_by_id = f.uuid("checkedById");
    let original = match f.raw("originalPresented") {
        Some(Value::Bool(true)) => true,
        _ => {
            f.fail("originalPresented", "invalid_literal", "Original required");
            false
        }
    };
    let mut classes = Vec::new();
    if let Some(Value::Array(items)) = f.raw("classes").cloned() {
        let mut seen = std::collections::HashSet::new();
        for (i, item) in items.iter().enumerate() {
            match open(item) {
                Ok(mut c) => {
                    let class = c.string("class", None, true).trim().to_uppercase();
                    let expires = c.opt_date("expiresOn");
                    if !class.is_empty() && !seen.insert(class.clone()) {
                        f.fail(&format!("classes.{i}.class"), "custom", "Duplicate class");
                    }
                    if !class.is_empty() {
                        classes.push(json!({ "class": class, "expiresOn": expires }));
                    }
                    f.absorb(c);
                }
                Err(_) => f.fail(&format!("classes.{i}"), "invalid_type", "Invalid input: expected object"),
            }
        }
    } else {
        f.fail("classes", "invalid_type", "Invalid input: expected array");
    }
    let document_expires_on = f.opt_date("documentExpiresOn");
    let note = f.string("note", Some(""), false);
    let token = if let Some(mut t) = f.nullable_child("token") {
        let kind = t.choice("kind", &["nfc", "barcode"], None);
        let code = t.string("code", None, true);
        f.absorb(t);
        Some((kind, code))
    } else if matches!(f.raw("token"), Some(Value::Null) | None) {
        None
    } else {
        f.fail("token", "invalid_type", "Invalid input: expected object");
        None
    };
    f.done()?;
    let _ = original;
    let checked_on = checked_on.expect("validated");
    let checked_by_id = checked_by_id.expect("validated");
    if checked_on.as_str() > berlin_today().as_str() {
        return Err(bad_request("masterdata.checkInFuture", json!({})));
    }
    let (_person, license_raw, _, _) = person_for_license(&auth, &user, id, Some(LICENSES_CHECK)).await?;
    let examiner_ok: bool = sqlx::query_scalar(
        r#"select exists(select 1 from masterdata.person where id = $1 and anonymized_at is null)"#,
    )
    .bind(checked_by_id)
    .fetch_one(&auth.db.pool)
    .await?;
    if !examiner_ok {
        return Err(bad_request("masterdata.unknownExaminer", json!({})));
    }
    if let Some((_, code)) = &token {
        assert_token_free(&auth, id, code).await?;
    }
    let mut license = read_driver_license(&license_raw);
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    if let Some(legacy) = license.get("legacyCheckedOn").and_then(Value::as_str).map(str::to_string) {
        let legacy_id = Uuid::now_v7();
        sqlx::query(
            r#"insert into masterdata.driver_license_check
               (id, person_id, checked_on, method, checked_by_id, original_presented, classes,
                self_declaration, terminal_id, device, request_id, note, recorded_at,
                cancelled_at, cancelled_by, cancel_reason)
               values ($1, $2, $3, 'legacy', null, false, $4, '', null, '', null, '', now(), null, null, null)"#,
        )
        .bind(legacy_id)
        .bind(id)
        .bind(day(&legacy))
        .bind(license.get("classes").cloned().unwrap_or(json!([])))
        .execute(&mut *tx)
        .await?;
        record_created(&mut tx, &actor, CHECK_TABLE, legacy_id, Some(person_parent(id)), CHECK_RENAMES).await?;
    }
    let open: Vec<Uuid> = sqlx::query_scalar(
        r#"select id from masterdata.driver_license_request
           where person_id = $1 and completed_by_check_id is null and withdrawn_at is null
           order by due_on"#,
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let check_id = Uuid::now_v7();
    sqlx::query(
        r#"insert into masterdata.driver_license_check
           (id, person_id, checked_on, method, checked_by_id, original_presented, classes,
            self_declaration, terminal_id, device, request_id, note, recorded_at,
            cancelled_at, cancelled_by, cancel_reason)
           values ($1, $2, $3, 'in-person', $4, true, $5, '', null, '', $6, $7, now(), null, null, null)"#,
    )
    .bind(check_id)
    .bind(id)
    .bind(day(&checked_on))
    .bind(checked_by_id)
    .bind(Value::Array(classes.clone()))
    .bind(open.first().map(|id| id.to_string()))
    .bind(&note)
    .execute(&mut *tx)
    .await?;
    record_created(&mut tx, &actor, CHECK_TABLE, check_id, Some(person_parent(id)), CHECK_RENAMES).await?;
    for req in &open {
        let before = load_fields(&mut tx, REQUEST_TABLE, *req, REQUEST_RENAMES, &[])
            .await?
            .unwrap_or_default();
        sqlx::query(r#"update masterdata.driver_license_request set completed_by_check_id = $2 where id = $1"#)
            .bind(req)
            .bind(check_id.to_string())
            .execute(&mut *tx)
            .await?;
        record_updated(&mut tx, &actor, REQUEST_TABLE, *req, Some(person_parent(id)), &before, REQUEST_RENAMES)
            .await?;
    }
    if let Some(obj) = license.as_object_mut() {
        obj.insert("classes".into(), Value::Array(classes));
        obj.insert("documentExpiresOn".into(), json!(document_expires_on));
        obj.insert("legacyCheckedOn".into(), Value::Null);
        obj.insert("expiryToVerify".into(), json!(false));
    }
    let next = refresh_last_check_conn(&mut tx, id, license).await?;
    let person_before = load_fields(&mut tx, PERSON_TABLE, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(r#"update masterdata.person set driver_license = $2 where id = $1"#)
        .bind(id)
        .bind(&next)
        .execute(&mut *tx)
        .await?;
    // Nest `person.driverLicense = next` + flush → `@Version` bump (kiosk self-check already does).
    if record_updated(&mut tx, &actor, PERSON_TABLE, id, None, &person_before, &[]).await? {
        bump_version(&mut tx, PERSON_TABLE, id).await?;
    }
    let registered = if let Some((kind, code)) = token {
        register_token_on_conn(&auth, &mut tx, &actor, &user, id, &kind, &code).await?
            .map(|(token_id, suffix, previous)| (kind, token_id, suffix, previous))
    } else {
        None
    };
    tx.commit().await?;
    if let Some((kind, token_id, suffix, previous)) = registered {
        audit(
            &auth.db.pool,
            &user,
            "masterdata.license-token-registered",
            json!({
                "personId": id.to_string(),
                "tokenId": token_id.to_string(),
                "kind": kind,
                "suffix": suffix,
                "replaced": previous.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
            }),
        )
        .await?;
    }
    Ok(Json(file_dto(&auth, &user, id).await?))
}

async fn assert_token_free(auth: &AuthState, person_id: Uuid, code: &str) -> ApiResult<(String, bool)> {
    if normalize_rfid(code).is_empty() {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    let Some(code_hash) = token_hash(code, auth.config.secret_key.as_deref()) else {
        return Err(ForgaError::new(StatusCode::SERVICE_UNAVAILABLE, "masterdata.noSecretKey"));
    };
    let active: Option<Uuid> = sqlx::query_scalar(
        r#"select person_id from masterdata.driver_license_token where code_hash = $1 and revoked_at is null"#,
    )
    .bind(&code_hash)
    .fetch_optional(&auth.db.pool)
    .await?;
    if active.is_some_and(|p| p != person_id) {
        return Err(conflict("masterdata.tokenTaken", json!({})));
    }
    if table_exists(&auth.db.pool, "masterdata.person_device_token").await {
        let device: Option<Uuid> = sqlx::query_scalar(
            r#"select person_id from masterdata.person_device_token where code_hash = $1 and revoked_at is null"#,
        )
        .bind(&code_hash)
        .fetch_optional(&auth.db.pool)
        .await?;
        if device.is_some_and(|p| p != person_id) {
            return Err(conflict("masterdata.tokenTaken", json!({})));
        }
    }
    Ok((code_hash, active.is_some()))
}

/// Registers a token inside an open transaction. Returns `(token_id, suffix, replaced)` when a new
/// token was created (caller writes the audit entry after commit).
async fn register_token_on_conn(
    auth: &AuthState,
    conn: &mut PgConnection,
    actor: &HistoryActor,
    user: &forga_core::auth::AuthedUser,
    person_id: Uuid,
    kind: &str,
    code: &str,
) -> ApiResult<Option<(Uuid, String, Vec<Uuid>)>> {
    let (code_hash, taken) = assert_token_free(auth, person_id, code).await?;
    if taken {
        return Ok(None);
    }
    let previous: Vec<Uuid> = sqlx::query_scalar(
        r#"select id from masterdata.driver_license_token where person_id = $1 and revoked_at is null"#,
    )
    .bind(person_id)
    .fetch_all(&mut *conn)
    .await?;
    for token_id in &previous {
        let before = load_fields(conn, TOKEN_TABLE, *token_id, TOKEN_RENAMES, TOKEN_HIDDEN)
            .await?
            .unwrap_or_default();
        sqlx::query(
            r#"update masterdata.driver_license_token
               set revoked_at = now(), revoked_by = $2, revoke_reason = 'replaced'
               where id = $1"#,
        )
        .bind(token_id)
        .bind(&user.display_name)
        .execute(&mut *conn)
        .await?;
        let after = load_fields(conn, TOKEN_TABLE, *token_id, TOKEN_RENAMES, TOKEN_HIDDEN)
            .await?
            .unwrap_or_default();
        if let Some(changes) = forga_core::history::updated_changes(&before, &after) {
            forga_core::history::record_history(
                conn,
                actor,
                forga_core::history::HistoryEntry {
                    entity: TOKEN_TABLE,
                    entity_id: token_id.to_string(),
                    parent: Some(person_parent(person_id)),
                    action: forga_core::history::UPDATED,
                    changes,
                },
            )
            .await?;
        }
    }
    let normalized = normalize_rfid(code);
    let token_id = Uuid::now_v7();
    let suffix = normalized.chars().rev().take(4).collect::<String>().chars().rev().collect::<String>();
    sqlx::query(
        r#"insert into masterdata.driver_license_token
           (id, person_id, kind, code_hash, suffix, registered_at, registered_by, revoked_at, revoked_by, revoke_reason)
           values ($1, $2, $3, $4, $5, now(), $6, null, null, null)"#,
    )
    .bind(token_id)
    .bind(person_id)
    .bind(kind)
    .bind(&code_hash)
    .bind(&suffix)
    .bind(&user.display_name)
    .execute(&mut *conn)
    .await?;
    record_created_skipping(
        conn,
        actor,
        TOKEN_TABLE,
        token_id,
        Some(person_parent(person_id)),
        TOKEN_RENAMES,
        TOKEN_HIDDEN,
    )
    .await?;
    Ok(Some((token_id, suffix, previous)))
}

async fn register_token_inner(
    auth: &AuthState,
    user: &forga_core::auth::AuthedUser,
    person_id: Uuid,
    kind: &str,
    code: &str,
) -> ApiResult<()> {
    let actor = HistoryActor::from(user);
    let mut tx = auth.db.pool.begin().await?;
    let created = register_token_on_conn(auth, &mut tx, &actor, user, person_id, kind, code).await?;
    tx.commit().await?;
    if let Some((token_id, suffix, previous)) = created {
        audit(
            &auth.db.pool,
            user,
            "masterdata.license-token-registered",
            json!({
                "personId": person_id.to_string(),
                "tokenId": token_id.to_string(),
                "kind": kind,
                "suffix": suffix,
                "replaced": previous.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
            }),
        )
        .await?;
    }
    Ok(())
}

/// `POST …/checks/{checkId}/cancel`
pub async fn cancel_check(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, check_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, LICENSES_CHECK).await?;
    let mut f = open(&body)?;
    let reason = f.string("reason", None, true);
    f.done()?;
    let _ = person_for_license(&auth, &user, id, Some(LICENSES_CHECK)).await?;
    let row = sqlx::query(
        r#"select cancelled_at from masterdata.driver_license_check where id = $1 and person_id = $2"#,
    )
    .bind(check_id)
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(not_found)?;
    if row.get::<Option<chrono::DateTime<chrono::Utc>>, _>("cancelled_at").is_some() {
        return Err(conflict("masterdata.checkCancelled", json!({})));
    }
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let check_before = load_fields(&mut tx, CHECK_TABLE, check_id, CHECK_RENAMES, &[])
        .await?
        .unwrap_or_default();
    sqlx::query(
        r#"update masterdata.driver_license_check
           set cancelled_at = now(), cancelled_by = $3, cancel_reason = $4
           where id = $1 and person_id = $2"#,
    )
    .bind(check_id)
    .bind(id)
    .bind(&user.display_name)
    .bind(&reason)
    .execute(&mut *tx)
    .await?;
    record_updated(&mut tx, &actor, CHECK_TABLE, check_id, Some(person_parent(id)), &check_before, CHECK_RENAMES)
        .await?;
    let license = read_driver_license(
        &sqlx::query_scalar::<_, Value>(r#"select driver_license from masterdata.person where id = $1"#)
            .bind(id)
            .fetch_one(&mut *tx)
            .await?,
    );
    let next = refresh_last_check_conn(&mut tx, id, license).await?;
    let person_before = load_fields(&mut tx, PERSON_TABLE, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(r#"update masterdata.person set driver_license = $2 where id = $1"#)
        .bind(id)
        .bind(&next)
        .execute(&mut *tx)
        .await?;
    // Nest `person.driverLicense = …` + flush → `@Version` bump.
    if record_updated(&mut tx, &actor, PERSON_TABLE, id, None, &person_before, &[]).await? {
        bump_version(&mut tx, PERSON_TABLE, id).await?;
    }
    tx.commit().await?;
    Ok(Json(file_dto(&auth, &user, id).await?))
}

/// `POST …/requests`
pub async fn request_license(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, LICENSES_CHECK).await?;
    let mut f = open(&body)?;
    let reason = f.string("reason", None, true);
    let due_on = f.date("dueOn");
    f.done()?;
    let due_on = due_on.expect("validated");
    let _ = person_for_license(&auth, &user, id, Some(LICENSES_CHECK)).await?;
    let request_id = Uuid::now_v7();
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    sqlx::query(
        r#"insert into masterdata.driver_license_request
           (id, person_id, reason, due_on, requested_at, requested_by, completed_by_check_id,
            withdrawn_at, withdrawn_by, withdraw_reason)
           values ($1, $2, $3, $4, now(), $5, null, null, null, null)"#,
    )
    .bind(request_id)
    .bind(id)
    .bind(&reason)
    .bind(day(&due_on))
    .bind(&user.display_name)
    .execute(&mut *tx)
    .await?;
    record_created(&mut tx, &actor, REQUEST_TABLE, request_id, Some(person_parent(id)), REQUEST_RENAMES).await?;
    tx.commit().await?;
    Ok(Json(file_dto(&auth, &user, id).await?))
}

/// `POST …/requests/{requestId}/withdraw`
pub async fn withdraw_request(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, request_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, LICENSES_CHECK).await?;
    let mut f = open(&body)?;
    let reason = f.string("reason", None, true);
    f.done()?;
    let _ = person_for_license(&auth, &user, id, Some(LICENSES_CHECK)).await?;
    let row = sqlx::query(
        r#"select completed_by_check_id, withdrawn_at from masterdata.driver_license_request
           where id = $1 and person_id = $2"#,
    )
    .bind(request_id)
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(not_found)?;
    if row.get::<Option<String>, _>("completed_by_check_id").is_some()
        || row.get::<Option<chrono::DateTime<chrono::Utc>>, _>("withdrawn_at").is_some()
    {
        return Err(conflict("masterdata.requestClosed", json!({})));
    }
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let before = load_fields(&mut tx, REQUEST_TABLE, request_id, REQUEST_RENAMES, &[])
        .await?
        .unwrap_or_default();
    sqlx::query(
        r#"update masterdata.driver_license_request
           set withdrawn_at = now(), withdrawn_by = $3, withdraw_reason = $4
           where id = $1"#,
    )
    .bind(request_id)
    .bind(id)
    .bind(&user.display_name)
    .bind(&reason)
    .execute(&mut *tx)
    .await?;
    record_updated(&mut tx, &actor, REQUEST_TABLE, request_id, Some(person_parent(id)), &before, REQUEST_RENAMES)
        .await?;
    tx.commit().await?;
    Ok(Json(file_dto(&auth, &user, id).await?))
}

/// `POST …/tokens`
pub async fn register_token(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, LICENSES_CHECK).await?;
    let mut f = open(&body)?;
    let kind = f.choice("kind", &["nfc", "barcode"], None);
    let code = f.string("code", None, true);
    f.done()?;
    let _ = person_for_license(&auth, &user, id, Some(LICENSES_CHECK)).await?;
    register_token_inner(&auth, &user, id, &kind, &code).await?;
    Ok(Json(file_dto(&auth, &user, id).await?))
}

/// `POST …/tokens/{tokenId}/revoke`
pub async fn revoke_token(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, token_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, LICENSES_CHECK).await?;
    let mut f = open(&body)?;
    let reason = f.string("reason", None, true);
    f.done()?;
    let _ = person_for_license(&auth, &user, id, Some(LICENSES_CHECK)).await?;
    let row = sqlx::query(
        r#"select suffix, revoked_at from masterdata.driver_license_token where id = $1 and person_id = $2"#,
    )
    .bind(token_id)
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(not_found)?;
    if row.get::<Option<chrono::DateTime<chrono::Utc>>, _>("revoked_at").is_none() {
        let actor = HistoryActor::from(&user);
        let mut tx = auth.db.pool.begin().await?;
        let before = load_fields(&mut tx, TOKEN_TABLE, token_id, TOKEN_RENAMES, TOKEN_HIDDEN)
            .await?
            .unwrap_or_default();
        sqlx::query(
            r#"update masterdata.driver_license_token
               set revoked_at = now(), revoked_by = $3, revoke_reason = $4
               where id = $1"#,
        )
        .bind(token_id)
        .bind(id)
        .bind(&user.display_name)
        .bind(&reason)
        .execute(&mut *tx)
        .await?;
        let after = load_fields(&mut tx, TOKEN_TABLE, token_id, TOKEN_RENAMES, TOKEN_HIDDEN)
            .await?
            .unwrap_or_default();
        if let Some(changes) = forga_core::history::updated_changes(&before, &after) {
            forga_core::history::record_history(
                &mut tx,
                &actor,
                forga_core::history::HistoryEntry {
                    entity: TOKEN_TABLE,
                    entity_id: token_id.to_string(),
                    parent: Some(person_parent(id)),
                    action: forga_core::history::UPDATED,
                    changes,
                },
            )
            .await?;
        }
        tx.commit().await?;
        audit(
            &auth.db.pool,
            &user,
            "masterdata.license-token-revoked",
            json!({
                "personId": id.to_string(),
                "tokenId": token_id.to_string(),
                "suffix": row.get::<String, _>("suffix"),
                "reason": reason,
            }),
        )
        .await?;
    }
    Ok(Json(file_dto(&auth, &user, id).await?))
}

/// Status of one person for the info terminal (`forga_core::license_lookup`); `None` for an unknown person.
async fn person_license_status(pool: &PgPool, person_id: &str) -> ApiResult<Option<LicenseStatus>> {
    let Ok(id) = Uuid::parse_str(person_id) else { return Ok(None) };
    let row = sqlx::query("select status, driver_license from masterdata.person where id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else { return Ok(None) };
    let status: String = row.get("status");
    let license = read_driver_license(&row.get::<Option<Value>, _>("driver_license").unwrap_or_else(|| json!({})));
    let as_of = forga_core::validate::berlin_today();
    let quals = valid_qualifications(pool, id, &as_of).await?;
    let checks = load_checks(pool, id).await?;
    let requests: Vec<String> = sqlx::query_scalar(
        r#"select due_on::text from masterdata.driver_license_request
           where person_id = $1 and completed_by_check_id is null and withdrawn_at is null order by due_on"#,
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    let settings = settings(pool).await?;
    Ok(Some(license_status(&status, &license, &quals, &check_tuple(&checks), &requests, &settings, &as_of)))
}

/// The dues of one person for the info terminal (`forga_core::license_lookup`).
pub(crate) async fn person_dues(pool: &PgPool, person_id: &str) -> ApiResult<Vec<Value>> {
    Ok(person_license_status(pool, person_id).await?.map(|s| s.dues).unwrap_or_default())
}

/// Self-check state of one person for the info terminal: (`off` / `allowed` / `in-person`, `inPersonDueOn`).
pub(crate) async fn person_self_check(pool: &PgPool, person_id: &str) -> ApiResult<Option<(String, Option<String>)>> {
    Ok(person_license_status(pool, person_id).await?.map(|s| (s.self_check.to_string(), s.in_person_due_on)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const AS_OF: &str = "2026-10-28";

    fn settings(mode: &str, interval_months: i32, self_check: bool) -> LicenseSettings {
        LicenseSettings {
            mode: mode.into(),
            interval_months,
            monitored_classes: ["C1", "C1E", "C", "CE"].map(String::from).to_vec(),
            driver_qualifications: vec!["machinist".into()],
            lead_days: 30,
            self_check,
            in_person_every_months: 12,
        }
    }

    fn on_occasion() -> LicenseSettings {
        settings("on-occasion", 6, false)
    }

    fn periodic() -> LicenseSettings {
        settings("periodic", 6, false)
    }

    fn self_checking() -> LicenseSettings {
        settings("periodic", 6, true)
    }

    fn license(classes: &[(&str, Option<&str>)]) -> Value {
        read_driver_license(&json!({ "classes": classes.iter().map(|(c, e)| json!({ "class": c, "expiresOn": e })).collect::<Vec<_>>() }))
    }

    fn default_license() -> Value {
        license(&[("B", None), ("C", Some("2031-04-16")), ("CE", Some("2031-04-16"))])
    }

    fn check(on: &str, method: &str, cancelled: bool) -> (String, String, bool) {
        (on.into(), method.into(), cancelled)
    }

    fn default_checks() -> Vec<(String, String, bool)> {
        vec![check("2026-04-16", "in-person", false)]
    }

    #[allow(clippy::too_many_arguments)]
    fn status_of(
        status: &str,
        license: &Value,
        qualifications: &[&str],
        checks: &[(String, String, bool)],
        requests: &[&str],
        settings: &LicenseSettings,
    ) -> LicenseStatus {
        let qualifications: Vec<String> = qualifications.iter().map(|q| q.to_string()).collect();
        let requests: Vec<String> = requests.iter().map(|r| r.to_string()).collect();
        license_status(status, license, &qualifications, checks, &requests, settings, AS_OF)
    }

    fn default_status(settings: &LicenseSettings) -> LicenseStatus {
        status_of("active", &default_license(), &[], &default_checks(), &[], settings)
    }

    fn due_pairs(status: &LicenseStatus) -> Vec<(String, String)> {
        status
            .dues
            .iter()
            .map(|d| (d["kind"].as_str().unwrap().to_string(), d["dueOn"].as_str().unwrap().to_string()))
            .collect()
    }

    #[test]
    fn monitors_active_members_with_a_monitored_class_or_a_driver_qualification_only() {
        assert!(default_status(&on_occasion()).monitored);
        assert!(!status_of("passive", &default_license(), &[], &default_checks(), &[], &on_occasion()).monitored);
        let only_b = license(&[("B", None)]);
        assert!(!status_of("active", &only_b, &[], &default_checks(), &[], &on_occasion()).monitored);
        assert!(status_of("active", &only_b, &["machinist"], &default_checks(), &[], &on_occasion()).monitored);
        let mut all = on_occasion();
        all.monitored_classes = vec!["B".into(), "BE".into()];
        assert!(status_of("active", &only_b, &[], &default_checks(), &[], &all).monitored);
    }

    #[test]
    fn has_no_periodic_deadline_in_the_on_occasion_mode() {
        let status = default_status(&on_occasion());
        assert_eq!(
            status.dues,
            vec![json!({ "kind": "driver-license-class-expires", "dueOn": "2031-04-16", "classes": ["C", "CE"], "inPerson": true })]
        );
        assert_eq!(status.state, Some("checked"));
        assert_eq!(status.next_expiry, Some(json!({ "dueOn": "2031-04-16", "classes": ["C", "CE"] })));

        let without_check = status_of("active", &default_license(), &[], &[], &[], &on_occasion());
        assert_eq!(without_check.dues[0]["kind"], "driver-license-first-check");
        assert_eq!(without_check.dues[0]["dueOn"], AS_OF);
        assert_eq!(without_check.state, Some("first-check-missing"));

        let requested = status_of("active", &default_license(), &[], &default_checks(), &["2026-11-11"], &on_occasion());
        assert_eq!(requested.dues[0]["kind"], "driver-license-request");
        assert_eq!(requested.dues[0]["dueOn"], "2026-11-11");
        assert_eq!(requested.state, Some("requested"));
    }

    #[test]
    fn keeps_the_expiry_per_class_and_a_passed_one_is_overdue() {
        let classes = license(&[("C1", Some("2026-10-01")), ("CE", Some("2026-11-04")), ("B", None)]);
        let status = status_of("active", &classes, &[], &default_checks(), &[], &on_occasion());
        let expiries: Vec<(String, Value)> = status.dues.iter().map(|d| (d["dueOn"].as_str().unwrap().to_string(), d["classes"].clone())).collect();
        assert_eq!(expiries, vec![("2026-10-01".to_string(), json!(["C1"])), ("2026-11-04".to_string(), json!(["CE"]))]);
        assert_eq!(status.state, Some("overdue"));
        let soon = status_of("active", &license(&[("CE", Some("2026-11-04"))]), &[], &default_checks(), &[], &on_occasion());
        assert_eq!(soon.state, Some("due"));
    }

    #[test]
    fn adds_the_interval_after_the_latest_valid_check_in_the_periodic_mode() {
        let checks = vec![check("2026-04-16", "in-person", false), check("2026-06-01", "in-person", true)];
        let status = status_of("active", &default_license(), &[], &checks, &[], &periodic());
        assert_eq!(
            status.dues[0],
            json!({ "kind": "driver-license-check-due", "dueOn": "2026-10-16", "classes": [], "inPerson": false })
        );
        assert_eq!(status.state, Some("overdue"));
    }

    #[test]
    fn marks_persons_with_a_driver_qualification_but_without_classes() {
        let status = status_of("active", &read_driver_license(&json!({})), &["machinist"], &[], &[], &on_occasion());
        assert_eq!(status.state, Some("classes-missing"));
        assert_eq!(status.dues[0]["kind"], "driver-license-first-check");
    }

    #[test]
    fn allows_self_checks_only_in_the_periodic_mode_with_self_checks_and_while_the_original_is_not_due() {
        assert_eq!(default_status(&on_occasion()).self_check, "off");
        assert_eq!(default_status(&periodic()).self_check, "off");
        let checks = vec![check("2026-04-16", "in-person", false), check("2026-10-01", "transponder", false)];
        let own = status_of("active", &default_license(), &[], &checks, &[], &self_checking());
        assert_eq!(own.self_check, "allowed");
        // The self-check postpones the periodic deadline, not the original.
        assert_eq!(
            due_pairs(&own),
            vec![
                ("driver-license-check-due".to_string(), "2027-04-01".to_string()),
                ("driver-license-in-person-due".to_string(), "2027-04-16".to_string()),
                ("driver-license-class-expires".to_string(), "2031-04-16".to_string()),
            ]
        );
        assert_eq!(own.in_person_due_on.as_deref(), Some("2027-04-16"));
        let self_check_of = |license: &Value, checks: &[(String, String, bool)], requests: &[&str]| {
            status_of("active", license, &[], checks, requests, &self_checking()).self_check
        };
        assert_eq!(self_check_of(&default_license(), &[], &[]), "in-person");
        assert_eq!(self_check_of(&default_license(), &default_checks(), &["2026-12-01"]), "in-person");
        assert_eq!(self_check_of(&default_license(), &[check("2025-10-01", "in-person", false)], &[]), "in-person");
        let expired = license(&[("CE", Some("2026-10-01"))]);
        assert_eq!(self_check_of(&expired, &default_checks(), &[]), "in-person");
    }

    #[test]
    fn reads_old_values_texts_become_classes_and_the_single_expiry_goes_to_time_limited_classes() {
        let upgraded = read_driver_license(&json!({ "classes": ["B", "ce"], "expiresOn": "2030-01-01", "lastCheckedOn": "2024-05-01" }));
        assert_eq!(upgraded["classes"], json!([{ "class": "B", "expiresOn": null }, { "class": "CE", "expiresOn": "2030-01-01" }]));
        assert_eq!(upgraded["lastCheckMethod"], "legacy");
        assert_eq!(upgraded["legacyCheckedOn"], "2024-05-01");
        assert_eq!(upgraded["expiryToVerify"], json!(true));
    }
}

