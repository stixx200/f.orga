//! Self-service person file (Nest `SelfController`): `GET/PUT /api/masterdata/me`.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::Json;
use axum_extra::extract::CookieJar;
use forga_core::access::assert_version;
use forga_core::auth::AuthState;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{load_fields, record_updated, HistoryActor};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::common::{Scope, PERSONS_SELF};
use crate::form::{is_email, open};
use crate::persons_write::{disabled_fields, person_dto_opts};

const PERSON_TABLE: &str = "masterdata.person";

fn is_valid_iban(iban: &str) -> bool {
    let b = iban.as_bytes();
    if b.len() < 15 || b.len() > 34 {
        return false;
    }
    if !(b[0].is_ascii_uppercase() && b[1].is_ascii_uppercase() && b[2].is_ascii_digit() && b[3].is_ascii_digit()) {
        return false;
    }
    if !b[4..].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) {
        return false;
    }
    let mut rest: u32 = 0;
    for c in iban[4..].chars().chain(iban[..4].chars()) {
        let digits = if c.is_ascii_digit() {
            c.to_string()
        } else {
            (c as u32 - 55).to_string()
        };
        for d in digits.chars() {
            rest = (rest * 10 + d.to_digit(10).unwrap()) % 97;
        }
    }
    rest == 1
}

fn own_person_id(user: &forga_core::auth::AuthedUser) -> ApiResult<Uuid> {
    user.person_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| ForgaError::new(axum::http::StatusCode::NOT_FOUND, "masterdata.noPerson"))
}

/// `GET /api/masterdata/me`
pub async fn get_me(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, PERSONS_SELF).await?;
    let id = own_person_id(&user)?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let dto = person_dto_opts(&auth, &scope, &user, &mut conn, id, true).await?;
    Ok(Json(dto))
}

/// `PUT /api/masterdata/me`
pub async fn update_me(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_SELF).await?;
    let id = own_person_id(&user)?;
    let mut f = open(&body)?;
    let version = f.opt_int("version", i32::MIN as i64, i32::MAX as i64);
    let street = f.string("street", Some(""), false);
    let postal_code = f.string("postalCode", Some(""), false);
    let city = f.string("city", Some(""), false);
    let phone_private = f.string("phonePrivate", Some(""), false);
    let phone_mobile = f.string("phoneMobile", Some(""), false);
    let phone_work = f.string("phoneWork", Some(""), false);
    let email = f.string("email", Some(""), false);
    if !email.is_empty() && !is_email(&email) {
        f.fail("email", "invalid_string", "Invalid email");
    }
    let mut bank: Option<Value> = None;
    if let Some(mut b) = f.child("bank") {
        let iban: String = b.string("iban", Some(""), false).split_whitespace().collect::<String>().to_uppercase();
        if !iban.is_empty() && !is_valid_iban(&iban) {
            b.fail("iban", "custom", "Invalid IBAN");
        }
        let account_holder = b.string("accountHolder", Some(""), false);
        // The business partner account is kept by the administration: it is not part of what a member saves.
        bank = Some(json!({ "iban": iban, "accountHolder": account_holder }));
        f.absorb(b);
    }
    f.done()?;
    let disabled = disabled_fields(&auth).await?;
    let keep = |field: &str| !disabled.contains(field);
    let phone_private = if keep("phonePrivate") { Some(phone_private) } else { None };
    let phone_work = if keep("phoneWork") { Some(phone_work) } else { None };
    let bank = bank.filter(|_| keep("bank"));

    let scope = Scope::load(&auth.db.pool, &user).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let current: i32 = sqlx::query_scalar(r#"select version from masterdata.person where id = $1 for update"#)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ForgaError::new(axum::http::StatusCode::NOT_FOUND, "masterdata.noPerson"))?;
    assert_version(current, version)?;
    // A person paid to a business partner account cannot replace it with an IBAN here (the administration keeps it).
    if bank.as_ref().is_some_and(|b| b["iban"].as_str().is_some_and(|i| !i.is_empty())) {
        let managed: bool = sqlx::query_scalar(
            r#"select coalesce(bank->>'businessPartner', '') <> '' from masterdata.person where id = $1"#,
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if managed {
            return Err(ForgaError::conflict("masterdata.payoutAccountManaged"));
        }
    }
    let before = load_fields(&mut tx, PERSON_TABLE, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update masterdata.person set
             street = $2, postal_code = $3, city = $4,
             phone_private = coalesce($5, phone_private),
             phone_mobile = $6,
             phone_work = coalesce($7, phone_work),
             email = $8,
             bank = case when $9::jsonb is null then bank else coalesce(bank, '{}'::jsonb) || $9::jsonb end,
             version = version + 1
           where id = $1"#,
    )
    .bind(id)
    .bind(&street)
    .bind(&postal_code)
    .bind(&city)
    .bind(&phone_private)
    .bind(&phone_mobile)
    .bind(&phone_work)
    .bind(&email)
    .bind(&bank)
    .execute(&mut *tx)
    .await?;
    record_updated(&mut tx, &actor, PERSON_TABLE, id, None, &before, &[]).await?;
    let dto = person_dto_opts(&auth, &scope, &user, &mut tx, id, true).await?;
    tx.commit().await?;
    Ok(Json(dto))
}
