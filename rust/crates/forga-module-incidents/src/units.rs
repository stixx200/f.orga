//! Brigade-wide units writing their own reports (Nest `IncidentUnitsRegistry`, `GET incidents/units`).
//!
//! Nest modules register their units at start-up (`INCIDENT_UNITS`); the Rust server has no module registry, so the
//! units of the modules that exist are listed here. A unit is offered for new reports while its module is active.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use forga_core::guard::require_user;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;

pub struct Unit {
    pub key: &'static str,
    /// Module registering the unit; while it is inactive the unit is not offered for new reports.
    pub module: &'static str,
    pub label: (&'static str, &'static str),
    pub short_label: (&'static str, &'static str),
    pub number_prefix: &'static str,
    pub read_permission: &'static str,
    pub write_permission: &'static str,
    pub review_permission: &'static str,
    /// `false`: persons in the unit report need no vehicle (the duty officer arrives in his own car).
    pub vehicle_required: bool,
}

pub const UNITS: &[Unit] = &[Unit {
    key: "duty-officer",
    module: "duty-officer",
    label: ("Einsatzleiter vom Dienst", "Duty officer"),
    short_label: ("EvD", "Duty officer"),
    number_prefix: "EvD",
    read_permission: "duty-officer.read",
    write_permission: "duty-officer.reports.write",
    review_permission: "duty-officer.reports.manage",
    vehicle_required: false,
}];

pub fn get_unit(key: Option<&str>) -> Option<&'static Unit> {
    let key = key?;
    UNITS.iter().find(|u| u.key == key)
}

pub fn unit_dto(unit: &Unit) -> Value {
    json!({
        "key": unit.key,
        "module": unit.module,
        "label": { "de": unit.label.0, "en": unit.label.1 },
        "shortLabel": { "de": unit.short_label.0, "en": unit.short_label.1 },
        "numberPrefix": unit.number_prefix,
        "readPermission": unit.read_permission,
        "writePermission": unit.write_permission,
        "reviewPermission": unit.review_permission,
        "vehicleRequired": unit.vehicle_required,
    })
}

/// The units of active modules (Nest `IncidentUnitsRegistry.active`).
pub async fn active_units(pool: &PgPool) -> Vec<&'static Unit> {
    let inactive: Vec<String> = sqlx::query_scalar("select id from core.module where not active")
        .fetch_all(pool)
        .await
        .unwrap_or_else(forga_core::error::log_default);
    UNITS.iter().filter(|u| !inactive.iter().any(|m| m == u.module)).collect()
}

#[derive(Deserialize)]
struct UnitsQuery {
    active: Option<String>,
}

/// Every logged-in user: the UI names unit reports with them.
async fn list(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Query(query): Query<UnitsQuery>) -> ApiResult<Json<Value>> {
    require_user(&auth, &jar, &headers).await?;
    let units: Vec<&Unit> = if query.active.as_deref() == Some("true") {
        active_units(&auth.db.pool).await
    } else {
        UNITS.iter().collect()
    };
    Ok(Json(json!(units.into_iter().map(unit_dto).collect::<Vec<_>>())))
}

pub fn routes(auth: AuthState) -> Router {
    Router::new().route("/api/incidents/units", get(list)).with_state(auth)
}
