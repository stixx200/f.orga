//! Permission catalog (Nest `PermissionRegistry` + `GET /api/core/permissions`).

use std::sync::OnceLock;

use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Debug, Clone, Deserialize)]
pub struct PermissionDef {
    pub id: String,
    pub name: Value,
    pub scope: String,
    #[serde(default, rename = "stepUp")]
    pub step_up: bool,
    #[serde(default)]
    pub privileged: bool,
    #[serde(default, rename = "tokenAllowed")]
    pub token_allowed: bool,
    #[serde(default)]
    pub explicit: bool,
}

fn catalog() -> &'static [PermissionDef] {
    static CATALOG: OnceLock<Vec<PermissionDef>> = OnceLock::new();
    CATALOG
        .get_or_init(|| {
            serde_json::from_str(include_str!("permissions_catalog.json")).unwrap_or_default()
        })
        .as_slice()
}

/// All known permissions (core + modules), for the role editor and token scopes.
pub fn all() -> &'static [PermissionDef] {
    catalog()
}

pub fn by_id(id: &str) -> Option<&'static PermissionDef> {
    catalog().iter().find(|p| p.id == id)
}

/// Nest `PermissionRegistry.tokenForbidden`.
pub fn token_forbidden(permission: &PermissionDef) -> bool {
    permission.privileged || (permission.step_up && !permission.token_allowed)
}

/// Nest `isValidPattern`: pattern matches at least one known permission.
pub fn is_valid_pattern(pattern: &str) -> bool {
    catalog().iter().any(|p| matches_pattern(pattern, &p.id, p.explicit))
}

/// Nest `matches(pattern, permission, explicit)`: `*` covers everything, an exact id covers itself, the module
/// wildcard does not cover explicit permissions.
pub fn matches_pattern(pattern: &str, permission: &str, explicit: bool) -> bool {
    if pattern == "*" || pattern == permission {
        return true;
    }
    if explicit {
        return false;
    }
    pattern
        .strip_suffix(".*")
        .is_some_and(|prefix| permission.starts_with(&format!("{prefix}.")))
}

/// Expand a role pattern against the catalog (Nest `expand` / grant computation).
pub fn expand_pattern(pattern: &str) -> Vec<String> {
    catalog()
        .iter()
        .filter(|p| matches_pattern(pattern, &p.id, p.explicit))
        .map(|p| p.id.clone())
        .collect()
}

/// DTO list for `GET /api/core/permissions`.
pub fn as_json() -> Value {
    Value::Array(
        catalog()
            .iter()
            .map(|p| {
                let mut obj = json!({
                    "id": p.id,
                    "name": p.name,
                    "scope": p.scope,
                });
                if p.step_up {
                    obj["stepUp"] = json!(true);
                }
                if p.privileged {
                    obj["privileged"] = json!(true);
                }
                if p.token_allowed {
                    obj["tokenAllowed"] = json!(true);
                }
                if p.explicit {
                    obj["explicit"] = json!(true);
                }
                obj
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_support_exact_ids_module_wildcards_and_everything() {
        assert!(matches_pattern("masterdata.persons.read", "masterdata.persons.read", false));
        assert!(matches_pattern("masterdata.*", "masterdata.persons.read", false));
        assert!(!matches_pattern("masterdata.*", "incidents.reports.release", false));
        assert!(matches_pattern("*", "incidents.reports.release", false));
        assert!(!matches_pattern("incidents.*", "incidents.reports.delete", true));
        assert!(matches_pattern("*", "incidents.reports.delete", true));
        assert!(matches_pattern("incidents.reports.delete", "incidents.reports.delete", true));
    }

    #[test]
    fn the_catalog_marks_delete_of_incident_reports_as_explicit() {
        // The explicit permission the grant tests rely on: not covered by the module wildcard.
        let delete = by_id("incidents.reports.delete").expect("catalog entry");
        assert!(delete.explicit);
        assert!(expand_pattern("incidents.*").iter().all(|id| id != "incidents.reports.delete"));
        assert!(expand_pattern("*").iter().any(|id| id == "incidents.reports.delete"));
    }
}
