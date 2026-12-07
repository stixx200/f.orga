//! Shared helpers of the masterdata write APIs: department-scoped permission checks (with the sub-department
//! inheritance of Nest), settings, audit log and error shortcuts.

use std::collections::HashMap;

use axum::http::StatusCode;
use forga_core::access::{forbidden, grant, Grant};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

pub const ORGANIZATION_MANAGE: &str = "masterdata.organization.manage";
pub const CATALOGS_MANAGE: &str = "masterdata.catalogs.manage";
pub const PERSONS_READ: &str = "masterdata.persons.read";
pub const PERSONS_WRITE: &str = "masterdata.persons.write";
pub const PERSONS_SENSITIVE: &str = "masterdata.persons.sensitive";
pub const PERSONS_SELF: &str = "masterdata.self";
pub const COURSES_PLAN: &str = "masterdata.courses.plan";
pub const LICENSES_CHECK: &str = "masterdata.licenses.check";
pub const ROLES_MANAGE: &str = "core.roles.manage";

pub fn not_found() -> ForgaError {
    ForgaError::not_found()
}

pub fn bad_request(code: &str, extra: Value) -> ForgaError {
    ForgaError::bad_request(code).with_params(extra)
}

pub fn conflict(code: &str, extra: Value) -> ForgaError {
    ForgaError::conflict(code).with_params(extra)
}

pub fn forbidden_with(code: &str, permissions: &[&str], extra: Value) -> ForgaError {
    let mut error = ForgaError::new(StatusCode::FORBIDDEN, code).with_params(extra);
    error.body.permissions = Some(permissions.iter().map(|p| p.to_string()).collect());
    error
}

/// Permissions of the user for one request, with the department tree: a department-scoped grant also covers the
/// departments below the assigned one (youth and veterans department of an operational department), like Nest
/// `computeGrants(…, subDepartments)`.
pub struct Scope<'a> {
    user: &'a AuthedUser,
    parents: HashMap<String, Option<String>>,
}

impl<'a> Scope<'a> {
    pub async fn load(pool: &PgPool, user: &'a AuthedUser) -> ApiResult<Scope<'a>> {
        let rows = sqlx::query(r#"select id::text as id, parent_id::text as parent_id from masterdata.department"#)
            .fetch_all(pool)
            .await?;
        let parents = rows
            .into_iter()
            .map(|r| (r.get::<String, _>("id"), r.get::<Option<String>, _>("parent_id")))
            .collect();
        Ok(Self { user, parents })
    }

    pub fn grant(&self, permission: &str) -> Option<Grant> {
        grant(self.user, permission)
    }

    pub fn is_brigade(&self, permission: &str) -> bool {
        self.grant(permission) == Some(Grant::Brigade)
    }

    /// Does the user hold the permission in the department (there, in a department above it, or brigade-wide)?
    pub fn can_in(&self, permission: &str, department_id: &str) -> bool {
        match self.grant(permission) {
            None => false,
            Some(Grant::Brigade) => true,
            Some(Grant::Departments(ids)) => {
                let mut seen = 0;
                let mut current = Some(department_id.to_string());
                while let Some(id) = current {
                    if ids.contains(&id) {
                        return true;
                    }
                    seen += 1;
                    if seen > 64 {
                        return false;
                    }
                    current = self.parents.get(&id).cloned().flatten();
                }
                false
            }
        }
    }

    /// Nest `requireDepartment`.
    pub fn require_in(&self, permission: &str, department_id: &str) -> ApiResult<()> {
        if self.can_in(permission, department_id) {
            Ok(())
        } else {
            Err(forbidden(permission))
        }
    }

    /// Nest `requireBrigade`.
    pub fn require_brigade(&self, permission: &str) -> ApiResult<()> {
        if self.is_brigade(permission) {
            Ok(())
        } else {
            Err(forbidden(permission))
        }
    }

    /// Departments covered by the grant (`None` = brigade-wide / all), including descendants via
    /// [`Self::can_in`] (same coverage Nest gets from `computeGrants` + `subDepartments`).
    pub fn covered_departments(&self, permission: &str) -> Option<Vec<String>> {
        match self.grant(permission) {
            Some(Grant::Brigade) => None,
            Some(Grant::Departments(_)) => Some(
                self.parents
                    .keys()
                    .filter(|id| self.can_in(permission, id))
                    .cloned()
                    .collect(),
            ),
            None => Some(Vec::new()),
        }
    }

    /// The permission waits for the step-up (Nest `user.stepUpRequired()`)?
    pub async fn step_up_blocks(&self, auth: &AuthState, permission: &str) -> ApiResult<bool> {
        auth.step_up_blocks(self.user, permission).await
    }
}

/// `403 auth.stepUpRequired` (with whether a second factor is enrolled).
pub fn step_up_required(user: &AuthedUser) -> ForgaError {
    ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled)
}

/// Nest `Audit.log`: writes immediately, independent of the caller's transaction.
pub async fn audit(pool: &PgPool, user: &AuthedUser, action: &str, details: Value) -> ApiResult<()> {
    sqlx::query(
        r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
           values ($1, now(), $2, $5, $3, $4)"#,
    )
    .bind(Uuid::now_v7())
    .bind(user.id.to_string())
    .bind(action)
    .bind(details)
    .bind(user.impersonator_id())
    .execute(pool)
    .await?;
    Ok(())
}

/// Membership rules (setting `masterdata.membership`) with the defaults of `MembershipSettings`.
#[derive(Debug, Clone)]
pub struct MembershipRules {
    pub probation_months: i32,
    pub minimum_age_youth: i32,
    pub minimum_age_operational: i32,
    pub minimum_age_incidents: i32,
    pub age_limit_operational: i32,
    pub veterans_application_age: i32,
    pub youth_end_age: i32,
    pub max_deputies: usize,
    pub probation_qualifications: Vec<String>,
    /// Years of service listed as anniversaries (`jubileeYears`).
    pub jubilee_years: Vec<i32>,
}

pub async fn membership_rules(pool: &PgPool) -> ApiResult<MembershipRules> {
    let value: Option<Value> =
        sqlx::query_scalar(r#"select value from core.setting where section = 'masterdata.membership'"#)
            .fetch_optional(pool)
            .await?;
    let value = value.unwrap_or_else(|| json!({}));
    let int = |key: &str, default: i64| value.get(key).and_then(Value::as_i64).unwrap_or(default) as i32;
    let probation_qualifications = value
        .get("probationQualifications")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let jubilee_years = value
        .get("jubileeYears")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_i64().map(|n| n as i32))
                .collect()
        })
        .unwrap_or_else(|| vec![10, 15, 20, 25, 30, 35, 40, 45, 50, 60, 70]);
    Ok(MembershipRules {
        probation_months: int("probationMonths", 12),
        minimum_age_youth: int("minimumAgeYouth", 10),
        minimum_age_operational: int("minimumAgeOperational", 17),
        minimum_age_incidents: int("minimumAgeIncidents", 18),
        age_limit_operational: int("ageLimitOperational", 65),
        veterans_application_age: int("veteransApplicationAge", 55),
        youth_end_age: int("youthEndAge", 18),
        max_deputies: int("maxDeputies", 3).max(0) as usize,
        probation_qualifications,
        jubilee_years,
    })
}

/// Is the module active (no `core.module` row = active)?
pub async fn module_active(pool: &PgPool, module: &str) -> bool {
    sqlx::query_scalar::<_, bool>(r#"select active from core.module where id = $1"#)
        .bind(module)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or(true)
}

pub async fn table_exists(pool: &PgPool, table: &str) -> bool {
    sqlx::query_scalar::<_, bool>(r#"select to_regclass($1) is not null"#)
        .bind(table)
        .fetch_one(pool)
        .await
        .unwrap_or(false)
}
