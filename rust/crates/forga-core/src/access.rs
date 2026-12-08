//! Department-scoped permission checks (Nest `AuthenticatedUser.can(permission, departmentId)` / `grant`).

use axum::http::StatusCode;
use serde_json::Value;

use crate::auth::AuthedUser;
use crate::error::ForgaError;

/// Effective grant of a permission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grant {
    Brigade,
    Departments(Vec<String>),
}

impl Grant {
    pub fn covers(&self, department_id: &str) -> bool {
        match self {
            Grant::Brigade => true,
            Grant::Departments(ids) => ids.iter().any(|d| d == department_id),
        }
    }
}

/// `brigade`, the allowed departments, or `None` (permission missing or waiting for the step-up).
pub fn grant(user: &AuthedUser, permission: &str) -> Option<Grant> {
    match user.permissions.get(permission)? {
        Value::String(s) if s == "brigade" => Some(Grant::Brigade),
        Value::Array(items) => Some(Grant::Departments(
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
        )),
        _ => None,
    }
}

/// Does the user hold the permission in this department (or brigade-wide)?
pub fn can_in(user: &AuthedUser, permission: &str, department_id: &str) -> bool {
    grant(user, permission).is_some_and(|g| g.covers(department_id))
}

/// Does the user hold the permission for the whole brigade?
pub fn is_brigade(user: &AuthedUser, permission: &str) -> bool {
    grant(user, permission) == Some(Grant::Brigade)
}

/// Nest `AuthenticatedUser.can(permission)` without a department: held anywhere (brigade or any department).
pub fn can_anywhere(user: &AuthedUser, permission: &str) -> bool {
    grant(user, permission).is_some()
}

/// Nest `PersonsService.can` / `EvidenceService.can`: brigade-wide, or in any of `department_ids`.
/// An empty list only passes with a brigade-wide grant (persons without a current department).
pub fn can_for_departments(user: &AuthedUser, permission: &str, department_ids: &[String]) -> bool {
    match grant(user, permission) {
        Some(Grant::Brigade) => true,
        Some(Grant::Departments(_)) => department_ids.iter().any(|d| can_in(user, permission, d)),
        None => false,
    }
}

/// Permission held including those waiting for the step-up (Nest `heldGrant` / `holds`).
pub fn holds(user: &AuthedUser, permission: &str) -> bool {
    user.permissions.contains_key(permission) || user.locked_permissions.contains_key(permission)
}

/// `403 auth.forbidden` with the missing permission.
pub fn forbidden(permission: &str) -> ForgaError {
    let mut error = ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden");
    error.body.permissions = Some(vec![permission.to_string()]);
    error
}

/// Department check of a service: `auth.forbidden` unless held in `department_id`.
pub fn require_in(user: &AuthedUser, permission: &str, department_id: &str) -> Result<(), ForgaError> {
    if can_in(user, permission, department_id) {
        Ok(())
    } else {
        Err(forbidden(permission))
    }
}

/// Brigade-wide check of a service: `auth.forbidden` unless held for the whole brigade.
pub fn require_brigade(user: &AuthedUser, permission: &str) -> Result<(), ForgaError> {
    if is_brigade(user, permission) {
        Ok(())
    } else {
        Err(forbidden(permission))
    }
}

/// `409 conflict.stale` when the client edited an older version (Nest `assertVersion`).
pub fn assert_version(current: i32, expected: Option<i32>) -> Result<(), ForgaError> {
    match expected {
        Some(expected) if expected != current => {
            Err(ForgaError::conflict("conflict.stale")
                .with_params(serde_json::json!({ "current": current, "expected": expected })))
        }
        _ => Ok(()),
    }
}

/// A user without any permission, for unit tests.
#[cfg(test)]
pub(crate) fn tests_support_user() -> AuthedUser {
    AuthedUser {
        id: uuid::Uuid::nil(),
        username: "user".into(),
        display_name: "User".into(),
        person_id: None,
        language: "de".into(),
        email: None,
        receive_digest: false,
        hidden_tasks: Value::Null,
        permissions: std::collections::HashMap::new(),
        elevated_until: None,
        session_persistent: false,
        mfa_enrolled: false,
        password_hash_present: false,
        oidc_subject: None,
        locked_permissions: std::collections::HashMap::new(),
        session_id: None,
        idle_minutes: None,
        impersonator: None,
        via_token: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(grants: &[(&str, Value)], locked: &[(&str, Value)]) -> AuthedUser {
        let mut user = tests_support_user();
        user.permissions = grants.iter().map(|(p, g)| (p.to_string(), g.clone())).collect();
        user.locked_permissions = locked.iter().map(|(p, g)| (p.to_string(), g.clone())).collect();
        user
    }

    #[test]
    fn can_checks_departments() {
        let u = user(&[("masterdata.persons.read", serde_json::json!(["ahornfeld"]))], &[]);
        assert!(can_anywhere(&u, "masterdata.persons.read"));
        assert!(can_in(&u, "masterdata.persons.read", "ahornfeld"));
        assert!(!can_in(&u, "masterdata.persons.read", "weidenhain"));
        assert!(!can_anywhere(&u, "incidents.reports.release"));
        assert!(!is_brigade(&u, "masterdata.persons.read"));
    }

    #[test]
    fn brigade_wide_grants_allow_every_department() {
        let u = user(&[("masterdata.persons.read", serde_json::json!("brigade"))], &[]);
        assert!(can_in(&u, "masterdata.persons.read", "weidenhain"));
        assert!(is_brigade(&u, "masterdata.persons.read"));
        assert!(!can_in(&u, "incidents.reports.release", "weidenhain"));
    }

    #[test]
    fn permissions_waiting_for_the_step_up_are_missing_but_held() {
        let u = user(&[("masterdata.persons.read", serde_json::json!("brigade"))], &[("masterdata.persons.sensitive", serde_json::json!(["ahornfeld"]))]);
        assert!(!can_anywhere(&u, "masterdata.persons.sensitive"));
        assert_eq!(grant(&u, "masterdata.persons.sensitive"), None);
        assert!(holds(&u, "masterdata.persons.sensitive"));
        assert!(holds(&u, "masterdata.persons.read"));
        assert!(!holds(&u, "incidents.reports.release"));
    }
}
