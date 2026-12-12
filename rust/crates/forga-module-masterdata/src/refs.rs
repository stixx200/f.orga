//! What refers to departments, stations, vehicles and catalog entries (Nest `OrganizationReferenceRegistry`,
//! `CatalogReferenceRegistry`). Nest collects counters from the active modules; here the counters are SQL queries on
//! the schemas of those modules, skipped while a module is inactive or its tables do not exist.

use forga_core::error::ApiResult;
use serde_json::{json, Value};
use sqlx::PgPool;

use crate::common::{conflict, module_active, table_exists};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrgKind {
    Department,
    Station,
    Vehicle,
}

impl OrgKind {
    pub fn as_str(self) -> &'static str {
        match self {
            OrgKind::Department => "department",
            OrgKind::Station => "station",
            OrgKind::Vehicle => "vehicle",
        }
    }
}

async fn count(pool: &PgPool, sql: &'static str, id: &str) -> ApiResult<i64> {
    Ok(sqlx::query_scalar::<_, i64>(sql).bind(id).fetch_one(pool).await?)
}

/// References per module (only modules with at least one).
async fn organization_usages(pool: &PgPool, kind: OrgKind, id: &str) -> ApiResult<Vec<(&'static str, i64)>> {
    let mut usages = vec![];
    // Role assignments of the core refer to departments by ID.
    if kind == OrgKind::Department {
        let n = count(pool, r#"select count(*) from core.role_assignment where department_id = $1"#, id).await?;
        usages.push(("core", n));
    }
    if module_active(pool, "equipment").await && table_exists(pool, "equipment.item").await {
        let sql = match kind {
            OrgKind::Department => {
                r#"select count(*) from equipment.item where department_id = $1 and status <> 'retired'"#
            }
            OrgKind::Station => r#"select count(*) from equipment.item where station_id = $1 and status <> 'retired'"#,
            // Equipment loaded on the vehicle blocks it. Its own item blocks it only once the item has inspections,
            // defects, usages or documents; an empty item does not, the mirror removes it after the deletion.
            OrgKind::Vehicle => {
                r#"select count(*) from equipment.item where vehicle_id = $1 and status <> 'retired'"#
            }
        };
        let mut used = count(pool, sql, id).await?;
        if kind == OrgKind::Vehicle {
            used += count(
                pool,
                r#"select count(*) from equipment.item i
                   where i.for_vehicle_id = $1
                     and (exists (select 1 from equipment.inspection x where x.item_id = i.id)
                          or exists (select 1 from equipment.defect x where x.item_id = i.id)
                          or exists (select 1 from equipment.usage x where x.item_id = i.id)
                          or exists (select 1 from core.attachment a
                                     where a.owner_type = 'equipment.vehicle-document' and a.owner_id = i.id::text))"#,
                id,
            )
            .await?;
        }
        usages.push(("equipment", used));
    }
    if kind == OrgKind::Department && module_active(pool, "clothing").await && table_exists(pool, "clothing.item").await
    {
        let n = count(
            pool,
            r#"select count(*) from clothing.item where department_id = $1 and status <> 'retired'"#,
            id,
        )
        .await?;
        usages.push(("clothing", n));
    }
    if module_active(pool, "incidents").await && table_exists(pool, "incidents.report").await {
        let n = match kind {
            OrgKind::Department => {
                count(pool, r#"select count(*) from incidents.report where department_id = $1"#, id).await?
            }
            OrgKind::Station => {
                count(
                    pool,
                    r#"select count(*) from incidents.report_personnel where standby_station_id = $1"#,
                    id,
                )
                .await?
            }
            OrgKind::Vehicle => {
                count(pool, r#"select count(*) from incidents.report_vehicle where vehicle_id = $1"#, id).await?
                    + count(pool, r#"select count(*) from incidents.report_personnel where vehicle_id = $1"#, id)
                        .await?
            }
        };
        usages.push(("incidents", n));
    }
    if kind == OrgKind::Station
        && module_active(pool, "info-terminal").await
        && table_exists(pool, "info_terminal.terminal").await
    {
        let n = count(
            pool,
            r#"select count(*) from info_terminal.terminal where station_id = $1 and revoked_at is null"#,
            id,
        )
        .await?;
        usages.push(("info-terminal", n));
    }
    Ok(usages.into_iter().filter(|(_, n)| *n > 0).collect())
}

/// `409 masterdata.inUse` with the referencing modules if any module still refers to the object.
pub async fn assert_organization_unused(pool: &PgPool, kind: OrgKind, id: &str) -> ApiResult<()> {
    let used = organization_usages(pool, kind, id).await?;
    if used.is_empty() {
        return Ok(());
    }
    Err(conflict(
        "masterdata.inUse",
        json!({
            "kind": kind.as_str(),
            "modules": used.iter().map(|(m, _)| *m).collect::<Vec<_>>(),
            "count": used.iter().map(|(_, n)| *n).sum::<i64>(),
        }),
    ))
}

/// Catalog entries the code of a module relies on (never deleted): `(module, kind, key)`.
const REQUIRED: &[(&str, &str, &str)] = &[
    ("masterdata", "qualification", "breathing-apparatus"),
    ("incidents", "qualification", "breathing-apparatus"),
    ("respiratory-protection", "qualification", "breathing-apparatus"),
    ("respiratory-protection", "qualification", "chemical-suit"),
    ("duty-officer", "function", "duty-officer"),
    ("promotions", "rank", "probation"),
    ("equipment", "qualification", "breathing-apparatus-officer"),
    ("equipment", "qualification", "equipment-officer"),
];

async fn masterdata_usage(pool: &PgPool, kind: &str, key: &str) -> ApiResult<i64> {
    let n = match kind {
        "qualification" => {
            let held = count(pool, r#"select count(*) from masterdata.person_qualification where qualification = $1"#, key)
                .await?;
            let courses = count(
                pool,
                r#"select count(*) from masterdata.course
                   where grants_qualifications ? $1 or required_qualifications ? $1"#,
                key,
            )
            .await?;
            let rules: Option<Value> =
                sqlx::query_scalar(r#"select value from core.setting where section = 'masterdata.membership'"#)
                    .fetch_optional(pool)
                    .await?;
            let in_rules = rules
                .as_ref()
                .and_then(|v| v.get("probationQualifications"))
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|k| k.as_str() == Some(key)));
            held + courses + i64::from(in_rules)
        }
        "rank" => count(pool, r#"select count(*) from masterdata.rank_assignment where rank = $1"#, key).await?,
        "honor" => count(pool, r#"select count(*) from masterdata.honor_award where honor = $1"#, key).await?,
        "office" => count(pool, r#"select count(*) from masterdata.office_assignment where office = $1"#, key).await?,
        "exit-reason" => count(pool, r#"select count(*) from masterdata.person where exit_reason = $1"#, key).await?,
        "vehicle-type" => count(pool, r#"select count(*) from masterdata.vehicle where vehicle_type = $1"#, key).await?,
        _ => 0,
    };
    Ok(n)
}

/// Nest `ruleReferences` (promotions catalog-usage): target rank + rank/qualification/office conditions.
fn promotion_rule_references(config: &Value, kind: &str, key: &str) -> i64 {
    fn in_condition(c: &Value, kind: &str, key: &str) -> i64 {
        match c.get("type").and_then(Value::as_str) {
            Some("and" | "or") => c
                .get("children")
                .and_then(Value::as_array)
                .map(|children| children.iter().map(|child| in_condition(child, kind, key)).sum())
                .unwrap_or(0),
            Some("rank") => {
                if kind == "rank"
                    && c
                        .get("ranks")
                        .and_then(Value::as_array)
                        .is_some_and(|ranks| ranks.iter().any(|r| r.as_str() == Some(key)))
                {
                    1
                } else {
                    0
                }
            }
            Some("qualification") => {
                if kind == "qualification"
                    && c
                        .get("keys")
                        .and_then(Value::as_array)
                        .is_some_and(|keys| keys.iter().any(|k| k.as_str() == Some(key)))
                {
                    1
                } else {
                    0
                }
            }
            Some("office") => {
                if kind == "office"
                    && c
                        .get("keys")
                        .and_then(Value::as_array)
                        .is_some_and(|keys| keys.iter().any(|k| k.as_str() == Some(key)))
                {
                    1
                } else {
                    0
                }
            }
            _ => 0,
        }
    }
    config
        .get("rules")
        .and_then(Value::as_array)
        .map(|rules| {
            rules
                .iter()
                .map(|rule| {
                    let target = i64::from(kind == "rank" && rule.get("rank").and_then(Value::as_str) == Some(key));
                    let cond = rule.get("condition").map(|c| in_condition(c, kind, key)).unwrap_or(0);
                    target + cond
                })
                .sum()
        })
        .unwrap_or(0)
}

/// Nest `promotions.module` catalogReferences: rules + exclusions + list entries.
async fn promotions_usage(pool: &PgPool, kind: &str, key: &str) -> ApiResult<i64> {
    if !module_active(pool, "promotions").await {
        return Ok(0);
    }
    let setting: Option<Value> =
        sqlx::query_scalar(r#"select value from core.setting where section = 'promotions.general'"#)
            .fetch_optional(pool)
            .await?;
    let mut n = setting.as_ref().map(|v| promotion_rule_references(v, kind, key)).unwrap_or(0);
    if kind != "rank" {
        return Ok(n);
    }
    if table_exists(pool, "promotions.exclusion").await {
        n += count(pool, r#"select count(*) from promotions.exclusion where target_rank = $1"#, key).await?;
    }
    if table_exists(pool, "promotions.promotion_list").await {
        let entries: Vec<Value> = sqlx::query_scalar(r#"select entries from promotions.promotion_list"#)
            .fetch_all(pool)
            .await?;
        n += entries
            .iter()
            .filter_map(Value::as_array)
            .flat_map(|a| a.iter())
            .filter(|e| {
                e.get("rank").and_then(Value::as_str) == Some(key)
                    || e.get("targetRank").and_then(Value::as_str) == Some(key)
            })
            .count() as i64;
    }
    Ok(n)
}

/// References per module (only modules with at least one).
pub async fn catalog_usages(pool: &PgPool, kind: &str, key: &str) -> ApiResult<Vec<(&'static str, i64)>> {
    let mut usages = vec![("masterdata", masterdata_usage(pool, kind, key).await?)];
    if kind == "function" && module_active(pool, "incidents").await && table_exists(pool, "incidents.report_personnel").await
    {
        let n = count(
            pool,
            r#"select count(*) from incidents.report_personnel where "function" = $1"#,
            key,
        )
        .await?;
        usages.push(("incidents", n));
    }
    if kind == "office" && module_active(pool, "compensation").await {
        let setting: Option<Value> =
            sqlx::query_scalar(r#"select value from core.setting where section = 'compensation.general'"#)
                .fetch_optional(pool)
                .await?;
        let n = setting
            .as_ref()
            .and_then(|v| v.get("functionAllowances"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter(|f| f.get("office").and_then(Value::as_str) == Some(key)).count() as i64)
            .unwrap_or(0);
        usages.push(("compensation", n));
    }
    usages.push(("promotions", promotions_usage(pool, kind, key).await?));
    Ok(usages.into_iter().filter(|(_, n)| *n > 0).collect())
}

#[cfg(test)]
mod tests {
    use super::promotion_rule_references;
    use serde_json::json;

    #[test]
    fn promotion_rule_references_counts_target_and_conditions() {
        let config = json!({
            "rules": [
                {
                    "rank": "oberfeuerwehrmann",
                    "condition": {
                        "type": "and",
                        "children": [
                            { "type": "rank", "ranks": ["feuerwehrmann"] },
                            { "type": "qualification", "keys": ["atemschutz"] },
                            { "type": "office", "keys": ["geraetewart"] }
                        ]
                    }
                },
                {
                    "rank": "hauptfeuerwehrmann",
                    "condition": { "type": "rank", "ranks": ["oberfeuerwehrmann"] }
                }
            ]
        });
        assert_eq!(promotion_rule_references(&config, "rank", "oberfeuerwehrmann"), 2);
        assert_eq!(promotion_rule_references(&config, "rank", "feuerwehrmann"), 1);
        assert_eq!(promotion_rule_references(&config, "qualification", "atemschutz"), 1);
        assert_eq!(promotion_rule_references(&config, "office", "geraetewart"), 1);
        assert_eq!(promotion_rule_references(&config, "rank", "unknown"), 0);
    }
}

/// `409 catalog.required` (modules relying on the entry) or `409 catalog.inUse` (references per module) unless the
/// entry may be deleted.
pub async fn assert_catalog_deletable(pool: &PgPool, kind: &str, key: &str) -> ApiResult<()> {
    let mut required_by: Vec<&str> = vec![];
    for (module, k, key_) in REQUIRED {
        if *k == kind && *key_ == key && !required_by.contains(module) && module_active(pool, module).await {
            required_by.push(module);
        }
    }
    if !required_by.is_empty() {
        return Err(conflict("catalog.required", json!({ "kind": kind, "key": key, "modules": required_by })));
    }
    let usages = catalog_usages(pool, kind, key).await?;
    if usages.is_empty() {
        return Ok(());
    }
    Err(conflict(
        "catalog.inUse",
        json!({
            "kind": kind,
            "key": key,
            "usages": usages.iter().map(|(m, n)| json!({ "module": m, "count": n })).collect::<Vec<_>>(),
            "modules": usages.iter().map(|(m, _)| *m).collect::<Vec<_>>(),
            "count": usages.iter().map(|(_, n)| *n).sum::<i64>(),
        }),
    ))
}
