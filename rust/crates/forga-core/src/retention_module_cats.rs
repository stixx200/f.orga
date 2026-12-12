//! Nest retention for incidents and training (candidates, execute, blockedBy / dependents).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};

use crate::validate::berlin_date;

const PARTY_CLEAR: &[(&str, Value)] = &[
    ("name", Value::String(String::new())),
    ("street", Value::String(String::new())),
    ("postalCode", Value::String(String::new())),
    ("city", Value::String(String::new())),
    ("phone", Value::String(String::new())),
    ("licensePlate", Value::String(String::new())),
    ("notes", Value::String(String::new())),
];

const REASON_MARKED: (&str, &str) = ("30 Jahre aufbewahren (Sonderfall)", "Keep for 30 years (special case)");
const REASON_CASUALTIES: (&str, &str) = ("Verletzte oder Tote", "Injured or dead");
const REASON_COST: (&str, &str) = ("Kostenersatz", "Cost recovery");
const REASON_DISASTER: (&str, &str) = ("Kat-Einsatz", "Disaster operation");

fn localized(de: &str, en: &str) -> Value {
    json!({ "de": de, "en": en })
}

fn clear_party_object(party: &mut Value) {
    if let Some(obj) = party.as_object_mut() {
        for (key, value) in PARTY_CLEAR {
            obj.insert((*key).to_string(), value.clone());
        }
    }
}

pub(crate) async fn attachment_counts(pool: &PgPool, owner_type: &str, owner_ids: &[String]) -> Result<HashMap<String, i32>, sqlx::Error> {
    if owner_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        r#"select owner_id, count(*)::int as n from core.attachment
           where owner_type = $1 and owner_id = any($2) group by owner_id"#,
    )
    .bind(owner_type)
    .bind(owner_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get::<String, _>("owner_id"), r.get::<i32, _>("n")))
        .collect())
}

/// Nest `IncidentsRetention.specialReasons`.
async fn special_reasons(pool: &PgPool, incident_ids: &[String]) -> Result<HashMap<String, Value>, sqlx::Error> {
    let mut casualties = HashSet::new();
    for part in incident_ids.chunks(500) {
        let from_personnel: Vec<String> = sqlx::query_scalar(
            r#"select distinct r.incident_id::text
               from incidents.report_personnel p
               join incidents.report r on r.id = p.report_id
               where r.incident_id::text = any($1) and (p.injured or p.killed)"#,
        )
        .bind(part)
        .fetch_all(pool)
        .await?;
        casualties.extend(from_personnel);
        let from_parties: Vec<String> = sqlx::query_scalar(
            r#"select distinct r.incident_id::text
               from incidents.involved_party p
               join incidents.report r on r.id = p.report_id
               where r.incident_id::text = any($1) and p.role = 'injured-party'"#,
        )
        .bind(part)
        .fetch_all(pool)
        .await?;
        casualties.extend(from_parties);
    }
    let rows = sqlx::query(
        r#"select i.id::text as id, retention_special, statistics,
                  exists (select 1 from cost_recovery.incident_assessment a where a.incident_id = i.id::text and a.chargeable) as chargeable
           from incidents.incident i where i.id::text = any($1)"#,
    )
    .bind(incident_ids)
    .fetch_all(pool)
    .await?;
    let mut reasons = HashMap::new();
    for r in rows {
        let id: String = r.get("id");
        let retention_special: bool = r.get("retention_special");
        let chargeable: bool = r.get("chargeable");
        let statistics: Option<Value> = r.get("statistics");
        let dead = statistics
            .as_ref()
            .and_then(|s| s.get("dead"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let disaster = statistics
            .as_ref()
            .and_then(|s| s.get("disasterOperation"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let reason = if retention_special {
            Some(localized(REASON_MARKED.0, REASON_MARKED.1))
        } else if casualties.contains(&id) || dead > 0 {
            Some(localized(REASON_CASUALTIES.0, REASON_CASUALTIES.1))
        } else if chargeable {
            Some(localized(REASON_COST.0, REASON_COST.1))
        } else if disaster {
            Some(localized(REASON_DISASTER.0, REASON_DISASTER.1))
        } else {
            None
        };
        if let Some(reason) = reason {
            reasons.insert(id, reason);
        }
    }
    Ok(reasons)
}

pub struct IncidentCandidate {
    pub id: String,
    pub label: String,
    pub neutral_label: String,
    pub event_date: String,
    pub reason: Option<Value>,
    pub attachments: i32,
}

/// Nest `IncidentsRetention.candidates` (subtype `special` vs other).
pub async fn incident_candidates(
    pool: &PgPool,
    cutoff: DateTime<Utc>,
    subtype: Option<&str>,
    final_action: &str,
) -> Result<Vec<IncidentCandidate>, sqlx::Error> {
    let want_special = subtype == Some("special");
    let sql = if final_action == "anonymize" {
        r#"select id::text as id, dispatch_number, alarm_keyword, alarmed_at
           from incidents.incident
           where alarmed_at < $1 and anonymized_at is null
           order by alarmed_at"#
    } else {
        r#"select id::text as id, dispatch_number, alarm_keyword, alarmed_at
           from incidents.incident
           where alarmed_at < $1
           order by alarmed_at"#
    };
    let rows = sqlx::query(sql).bind(cutoff).fetch_all(pool).await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<String> = rows.iter().map(|r| r.get("id")).collect();
    let reasons = special_reasons(pool, &ids).await?;
    let due: Vec<_> = rows
        .into_iter()
        .filter(|r| reasons.contains_key(&r.get::<String, _>("id")) == want_special)
        .collect();
    if due.is_empty() {
        return Ok(Vec::new());
    }
    let due_ids: Vec<String> = due.iter().map(|r| r.get("id")).collect();
    let reports = sqlx::query(r#"select id::text as id, incident_id::text as incident_id from incidents.report where incident_id::text = any($1)"#)
        .bind(&due_ids)
        .fetch_all(pool)
        .await?;
    let report_ids: Vec<String> = reports.iter().map(|r| r.get("id")).collect();
    let counts = attachment_counts(pool, "incidents.report", &report_ids).await?;
    let mut attachments: HashMap<String, i32> = HashMap::new();
    for r in &reports {
        let incident_id: String = r.get("incident_id");
        let report_id: String = r.get("id");
        *attachments.entry(incident_id).or_default() += counts.get(&report_id).copied().unwrap_or(0);
    }
    Ok(due
        .into_iter()
        .map(|r| {
            let id: String = r.get("id");
            let dispatch: String = r.get("dispatch_number");
            let keyword: String = r.get("alarm_keyword");
            let alarmed: DateTime<Utc> = r.get("alarmed_at");
            IncidentCandidate {
                id: id.clone(),
                label: format!("{dispatch} · {keyword}"),
                neutral_label: dispatch,
                event_date: berlin_date(alarmed),
                reason: reasons.get(&id).cloned(),
                attachments: attachments.get(&id).copied().unwrap_or(0),
            }
        })
        .collect())
}

pub struct SimpleCandidate {
    pub id: String,
    pub label: String,
    pub neutral_label: String,
    pub event_date: String,
    pub attachments: i32,
}

/// Nest involved-parties retention candidates (record = incident with named parties).
pub async fn involved_party_candidates(pool: &PgPool, cutoff: DateTime<Utc>) -> Result<Vec<SimpleCandidate>, sqlx::Error> {
    let rows = sqlx::query(
        r#"select distinct i.id::text as id, i.dispatch_number, i.alarm_keyword, i.alarmed_at
           from incidents.incident i
           join incidents.report r on r.incident_id = i.id
           join incidents.involved_party p on p.report_id = r.id
           where i.alarmed_at < $1 and i.anonymized_at is null and p.name <> ''
           order by i.alarmed_at"#,
    )
    .bind(cutoff)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let dispatch: String = r.get("dispatch_number");
            let keyword: String = r.get("alarm_keyword");
            let label = format!("{dispatch} · {keyword}");
            let alarmed: DateTime<Utc> = r.get("alarmed_at");
            SimpleCandidate {
                id: r.get("id"),
                label: label.clone(),
                neutral_label: label,
                event_date: berlin_date(alarmed),
                attachments: 0,
            }
        })
        .collect())
}

/// Nest `TrainingRetention.candidates`.
pub async fn training_session_candidates(
    pool: &PgPool,
    cutoff: DateTime<Utc>,
    subtype: Option<&str>,
    own_subtypes: &[String],
) -> Result<Vec<SimpleCandidate>, sqlx::Error> {
    let rows = if let Some(subtype) = subtype {
        sqlx::query(
            r#"select id::text as id, title, starts_at from training.session
               where starts_at < $1 and type = $2 order by starts_at"#,
        )
        .bind(cutoff)
        .bind(subtype)
        .fetch_all(pool)
        .await?
    } else if !own_subtypes.is_empty() {
        sqlx::query(
            r#"select id::text as id, title, starts_at from training.session
               where starts_at < $1 and not (type = any($2)) order by starts_at"#,
        )
        .bind(cutoff)
        .bind(own_subtypes)
        .fetch_all(pool)
        .await?
    } else {
        sqlx::query(
            r#"select id::text as id, title, starts_at from training.session
               where starts_at < $1 order by starts_at"#,
        )
        .bind(cutoff)
        .fetch_all(pool)
        .await?
    };
    let ids: Vec<String> = rows.iter().map(|r| r.get("id")).collect();
    let counts = attachment_counts(pool, "training.session", &ids).await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let id: String = r.get("id");
            let title: String = r.get("title");
            let starts: DateTime<Utc> = r.get("starts_at");
            SimpleCandidate {
                id: id.clone(),
                label: title.clone(),
                neutral_label: title,
                event_date: berlin_date(starts),
                attachments: counts.get(&id).copied().unwrap_or(0),
            }
        })
        .collect())
}

async fn report_ids_for_incidents(pool: &PgPool, incident_ids: &[String]) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(r#"select id::text from incidents.report where incident_id::text = any($1)"#)
        .bind(incident_ids)
        .fetch_all(pool)
        .await
}

async fn remove_incident_history(pool: &PgPool, incident_ids: &[String], report_ids: &[String]) -> Result<(), sqlx::Error> {
    if report_ids.is_empty() {
        sqlx::query(r#"delete from core.history where entity = 'incidents.incident' and entity_id = any($1)"#)
            .bind(incident_ids)
            .execute(pool)
            .await?;
    } else {
        sqlx::query(
            r#"delete from core.history
               where (entity = 'incidents.incident' and entity_id = any($1))
                  or (entity = 'incidents.report' and entity_id = any($2))
                  or (parent_entity = 'incidents.report' and parent_id = any($2))"#,
        )
        .bind(incident_ids)
        .bind(report_ids)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Nest involved-parties scrub of report revisions + party history (all parties of the report).
async fn scrub_report_parties(pool: &PgPool, report_id: &str) -> Result<(), sqlx::Error> {
    let revisions = sqlx::query(r#"select id, content from incidents.report_revision where report_id::text = $1"#)
        .bind(report_id)
        .fetch_all(pool)
        .await?;
    for rev in revisions {
        let id: uuid::Uuid = rev.get("id");
        let mut content: Value = rev.get("content");
        let Some(parties) = content.get_mut("involvedParties").and_then(|v| v.as_array_mut()) else {
            continue;
        };
        let mut changed = false;
        for party in parties.iter_mut() {
            clear_party_object(party);
            changed = true;
        }
        if changed {
            sqlx::query(r#"update incidents.report_revision set content = $2 where id = $1"#)
                .bind(id)
                .bind(&content)
                .execute(pool)
                .await?;
        }
    }
    sqlx::query(
        r#"delete from core.history
           where entity = 'incidents.involved_party' and parent_entity = 'incidents.report' and parent_id = $1"#,
    )
    .bind(report_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Nest `IncidentsRetention.anonymize`.
pub async fn anonymize_incidents(pool: &PgPool, ids: &[String]) -> Result<u64, sqlx::Error> {
    if ids.is_empty() {
        return Ok(0);
    }
    let mut count = 0u64;
    for part in ids.chunks(200) {
        let incidents = sqlx::query(
            r#"select id::text as id, location from incidents.incident
               where id::text = any($1) and anonymized_at is null"#,
        )
        .bind(part)
        .fetch_all(pool)
        .await?;
        if incidents.is_empty() {
            continue;
        }
        let incident_ids: Vec<String> = incidents.iter().map(|r| r.get("id")).collect();
        let report_ids = report_ids_for_incidents(pool, &incident_ids).await?;
        for row in &incidents {
            let id: String = row.get("id");
            let mut location: Value = row.get("location");
            if let Some(obj) = location.as_object_mut() {
                obj.insert("street".into(), json!(""));
                obj.insert("houseNumber".into(), json!(""));
                obj.insert("object".into(), json!(""));
                obj.insert("addition".into(), json!(""));
                obj.insert("latitude".into(), Value::Null);
                obj.insert("longitude".into(), Value::Null);
            }
            sqlx::query(
                r#"update incidents.incident
                   set alarm_message = '', location = $2, chargeable_reason = '', notes = '', anonymized_at = now()
                   where id::text = $1"#,
            )
            .bind(&id)
            .bind(&location)
            .execute(pool)
            .await?;
            // The reason of the assessment (cost recovery) names the cause of the incident like the notes do.
            sqlx::query("update cost_recovery.incident_assessment set reason = '' where incident_id = $1")
                .bind(&id)
                .execute(pool)
                .await?;
        }
        if !report_ids.is_empty() {
            sqlx::query(
                r#"update incidents.report
                   set situation = '', actions = '', cause = '', incident_commander = '',
                       return_comment = null, locked_by = null, acknowledgements = '[]'::jsonb
                   where id::text = any($1)"#,
            )
            .bind(&report_ids)
            .execute(pool)
            .await?;
            sqlx::query(
                r#"update incidents.report_personnel
                   set guest_name = '', compensation_override = null
                   where report_id::text = any($1)"#,
            )
            .bind(&report_ids)
            .execute(pool)
            .await?;
            sqlx::query(
                r#"update incidents.involved_party
                   set name = '', street = '', postal_code = '', city = '', phone = '', license_plate = '', notes = ''
                   where report_id::text = any($1)"#,
            )
            .bind(&report_ids)
            .execute(pool)
            .await?;
            sqlx::query(r#"update incidents.other_agency set notes = '' where report_id::text = any($1)"#)
                .bind(&report_ids)
                .execute(pool)
                .await?;
            sqlx::query(r#"delete from incidents.report_revision where report_id::text = any($1)"#)
                .bind(&report_ids)
                .execute(pool)
                .await?;
            sqlx::query(r#"delete from core.attachment where owner_type = 'incidents.report' and owner_id = any($1)"#)
                .bind(&report_ids)
                .execute(pool)
                .await?;
        }
        remove_incident_history(pool, &incident_ids, &report_ids).await?;
        // The reason of the assessment is in the history in plain text.
        sqlx::query("delete from core.history where entity = $1 and entity_id = any($2)")
            .bind(crate::incident_assessment::ENTITY)
            .bind(&incident_ids)
            .execute(pool)
            .await?;
        // Nest duty-officer retention dependent: clear exemption reason / drop its history.
        duty_officer_incident_dependent(pool, &incident_ids, "anonymize").await?;
        count += incident_ids.len() as u64;
    }
    Ok(count)
}

/// Nest `DutyOfficerRetention` dependent of `incidents.incidents`.
async fn duty_officer_incident_dependent(pool: &PgPool, incident_ids: &[String], action: &str) -> Result<(), sqlx::Error> {
    if incident_ids.is_empty() {
        return Ok(());
    }
    if !module_active(pool, "duty-officer").await || !table_exists(pool, "duty_officer.incident_exemption").await {
        return Ok(());
    }
    let exemptions: Vec<String> = sqlx::query_scalar(
        r#"select id::text from duty_officer.incident_exemption where incident_id::text = any($1)"#,
    )
    .bind(incident_ids)
    .fetch_all(pool)
    .await?;
    if action == "delete" {
        if table_exists(pool, "duty_officer.expected_report").await {
            sqlx::query(r#"delete from duty_officer.expected_report where incident_id::text = any($1)"#)
                .bind(incident_ids)
                .execute(pool)
                .await?;
        }
        sqlx::query(r#"delete from duty_officer.incident_exemption where incident_id::text = any($1)"#)
            .bind(incident_ids)
            .execute(pool)
            .await?;
    } else {
        // The reason may name persons ("EvD war erkrankt").
        sqlx::query(
            r#"update duty_officer.incident_exemption
               set reason = '', "by" = ''
               where incident_id::text = any($1)"#,
        )
        .bind(incident_ids)
        .execute(pool)
        .await?;
    }
    if !exemptions.is_empty() {
        sqlx::query(
            r#"delete from core.history
               where entity = 'duty_officer.incident_exemption' and entity_id = any($1)"#,
        )
        .bind(&exemptions)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Nest equipment retention dependent: `UsageEntity` has no FK to reports/sessions (`report_id` varchar),
/// so delete must remove usage where `reportId ∈ {record.id ∪ children}` (incident id + report ids).
async fn delete_equipment_usage(pool: &PgPool, report_ids: &[String]) -> Result<(), sqlx::Error> {
    if report_ids.is_empty() {
        return Ok(());
    }
    if !module_active(pool, "equipment").await || !table_exists(pool, "equipment.usage").await {
        return Ok(());
    }
    sqlx::query(r#"delete from equipment.usage where report_id = any($1)"#)
        .bind(report_ids)
        .execute(pool)
        .await?;
    Ok(())
}

/// Nest `IncidentsRetention.delete` (+ cost-recovery / duty-officer / equipment-usage dependents).
pub async fn delete_incidents(pool: &PgPool, ids: &[String]) -> Result<u64, sqlx::Error> {
    if ids.is_empty() {
        return Ok(0);
    }
    let mut count = 0u64;
    for part in ids.chunks(200) {
        let report_ids = report_ids_for_incidents(pool, part).await?;
        if !report_ids.is_empty() {
            sqlx::query(r#"delete from core.attachment where owner_type = 'incidents.report' and owner_id = any($1)"#)
                .bind(&report_ids)
                .execute(pool)
                .await?;
        }
        remove_incident_history(pool, part, &report_ids).await?;
        // Dependents first (Nest `executeRecords`): legal grounds of deleted incidents.
        sqlx::query(r#"delete from cost_recovery.incident_offense where incident_id::text = any($1)"#)
            .bind(part)
            .execute(pool)
            .await?;
        sqlx::query(r#"delete from core.history where entity = 'cost_recovery.incident_offense' and entity_id = any($1)"#)
            .bind(part)
            .execute(pool)
            .await?;
        crate::incident_assessment::delete_for(&mut *pool.acquire().await?, part).await?;
        duty_officer_incident_dependent(pool, part, "delete").await?;
        // Nest `EquipmentRetention` dependent: ids = incident ids ∪ report ids.
        let mut usage_ids: Vec<String> = part.to_vec();
        usage_ids.extend(report_ids.iter().cloned());
        delete_equipment_usage(pool, &usage_ids).await?;
        count += sqlx::query(r#"delete from incidents.incident where id::text = any($1)"#)
            .bind(part)
            .execute(pool)
            .await?
            .rows_affected();
    }
    Ok(count)
}

/// Nest involved-parties retention execute (anonymise parties of the incidents).
pub async fn anonymize_involved_parties(pool: &PgPool, incident_ids: &[String]) -> Result<u64, sqlx::Error> {
    if incident_ids.is_empty() {
        return Ok(0);
    }
    let report_ids = report_ids_for_incidents(pool, incident_ids).await?;
    for report_id in &report_ids {
        scrub_report_parties(pool, report_id).await?;
        sqlx::query(
            r#"update incidents.involved_party
               set name = '', street = '', postal_code = '', city = '', phone = '', license_plate = '', notes = ''
               where report_id::text = $1"#,
        )
        .bind(report_id)
        .execute(pool)
        .await?;
    }
    Ok(incident_ids.len() as u64)
}

/// Nest `TrainingRetention.delete` (+ equipment-usage dependent).
pub async fn delete_training_sessions(pool: &PgPool, ids: &[String]) -> Result<u64, sqlx::Error> {
    if ids.is_empty() {
        return Ok(0);
    }
    let attendance: Vec<String> =
        sqlx::query_scalar(r#"select id::text from training.attendance where session_id::text = any($1)"#)
            .bind(ids)
            .fetch_all(pool)
            .await?;
    sqlx::query(r#"delete from core.attachment where owner_type = 'training.session' and owner_id = any($1)"#)
        .bind(ids)
        .execute(pool)
        .await?;
    if attendance.is_empty() {
        sqlx::query(
            r#"delete from core.history
               where (entity = 'training.session' and entity_id = any($1))
                  or (parent_entity = 'training.session' and parent_id = any($1))"#,
        )
        .bind(ids)
        .execute(pool)
        .await?;
    } else {
        sqlx::query(
            r#"delete from core.history
               where (entity = 'training.session' and entity_id = any($1))
                  or (parent_entity = 'training.session' and parent_id = any($1))
                  or (entity = 'training.attendance' and entity_id = any($2))"#,
        )
        .bind(ids)
        .bind(&attendance)
        .execute(pool)
        .await?;
    }
    // Nest `EquipmentRetention` dependent on `training.sessions` (session id = usage.report_id).
    delete_equipment_usage(pool, ids).await?;
    Ok(sqlx::query(r#"delete from training.session where id::text = any($1)"#)
        .bind(ids)
        .execute(pool)
        .await?
        .rows_affected())
}

async fn module_active(pool: &PgPool, module: &str) -> bool {
    sqlx::query_scalar::<_, bool>(r#"select active from core.module where id = $1"#)
        .bind(module)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or(true)
}

async fn table_exists(pool: &PgPool, table: &str) -> bool {
    sqlx::query_scalar::<_, bool>(r#"select to_regclass($1) is not null"#)
        .bind(table)
        .fetch_one(pool)
        .await
        .unwrap_or(false)
}

async fn count_scalar(pool: &PgPool, sql: &'static str, id: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar::<_, i64>(sql).bind(id).fetch_one(pool).await
}

/// Nest `OrganizationReferenceRegistry.assertUnused('vehicle')` → `retention.referenced` when still in use.
async fn vehicle_referenced(pool: &PgPool, id: &str) -> Result<bool, sqlx::Error> {
    let mut total = 0i64;
    if module_active(pool, "equipment").await && table_exists(pool, "equipment.item").await {
        total += count_scalar(
            pool,
            r#"select count(*) from equipment.item
               where (vehicle_id = $1 or for_vehicle_id = $1) and status <> 'retired'"#,
            id,
        )
        .await?;
    }
    if module_active(pool, "incidents").await && table_exists(pool, "incidents.report").await {
        total += count_scalar(pool, r#"select count(*) from incidents.report_vehicle where vehicle_id = $1"#, id).await?;
        total += count_scalar(pool, r#"select count(*) from incidents.report_personnel where vehicle_id = $1"#, id).await?;
    }
    Ok(total > 0)
}

/// Nest `blocked` for incidents / training / retired vehicles (cost notices, compensation, org refs).
pub async fn blocked_by(pool: &PgPool, category: &str, ids: &[String], action: &str) -> Result<HashMap<String, String>, sqlx::Error> {
    let mut result = HashMap::new();
    if ids.is_empty() {
        return Ok(result);
    }
    // Nest vehicle `blockedBy` ignores action; other categories only block on delete.
    if category == "masterdata.vehicles-retired" {
        for id in ids {
            if vehicle_referenced(pool, id).await? {
                result.insert(id.clone(), "retention.referenced".into());
            }
        }
        return Ok(result);
    }
    if action != "delete" {
        return Ok(result);
    }
    match category {
        "incidents.incidents" => {
            let open: Vec<String> = sqlx::query_scalar(
                r#"select distinct incident_id::text from cost_recovery.notice
                   where incident_id::text = any($1)
                     and status not in ('paid', 'cancelled', 'amended', 'discarded')"#,
            )
            .bind(ids)
            .fetch_all(pool)
            .await?;
            for id in open {
                result.insert(id, "retention.costNoticeOpen".into());
            }
            let reports = sqlx::query(
                r#"select id::text as id, incident_id::text as incident_id
                   from incidents.report where incident_id::text = any($1)"#,
            )
            .bind(ids)
            .fetch_all(pool)
            .await?;
            let mut report_to_incident = HashMap::new();
            let mut report_ids = Vec::new();
            for r in reports {
                let report_id: String = r.get("id");
                let incident_id: String = r.get("incident_id");
                report_to_incident.insert(report_id.clone(), incident_id);
                report_ids.push(report_id);
            }
            if !report_ids.is_empty() {
                let kept: Vec<String> = sqlx::query_scalar(
                    r#"select distinct source_id from compensation.item
                       where source = 'incident' and source_id = any($1)"#,
                )
                .bind(&report_ids)
                .fetch_all(pool)
                .await?;
                for source_id in kept {
                    if let Some(incident_id) = report_to_incident.get(&source_id) {
                        result.entry(incident_id.clone()).or_insert_with(|| "retention.payoutKept".into());
                    }
                }
            }
        }
        "training.sessions" => {
            let kept: Vec<String> = sqlx::query_scalar(
                r#"select distinct source_id from compensation.item
                   where source = 'training' and source_id = any($1)"#,
            )
            .bind(ids)
            .fetch_all(pool)
            .await?;
            for id in kept {
                result.insert(id, "retention.payoutKept".into());
            }
        }
        _ => {}
    }
    Ok(result)
}

pub async fn training_session_type_keys(pool: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(r#"select key from training.session_type order by sort_order asc, key asc"#)
        .fetch_all(pool)
        .await
}
