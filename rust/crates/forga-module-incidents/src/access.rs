//! Access rules of incident reports (Nest `ReportsService`: `canRead`, `canWrite`, `canReview`, `assertWrite`, ...).

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use forga_core::access::{can_in, forbidden, grant, is_brigade, Grant};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::history::HistoryActor;
use serde_json::{json, Value};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::units::get_unit;

pub const READ: &str = "incidents.reports.read";
pub const WRITE: &str = "incidents.reports.write";
/// Delete unlocked drafts; not included in `incidents.*`, the administrator role holds it through `*`.
pub const DELETE_REPORT: &str = "incidents.reports.delete";
pub const RELEASE: &str = "incidents.reports.release";
pub const UNLOCK: &str = "incidents.reports.unlock";
/// Department-level pre-review: return reports to their authors and remind authors.
pub const REVIEW: &str = "incidents.reports.review";
/// Costs and notes of the whole incident (commander).
pub const COSTS: &str = "incidents.costs";
/// "Injured"/"killed" in the personnel (health data).
pub const INJURIES: &str = "incidents.injuries.read";

/// Who acted, for the history (the administrator behind an impersonation is noted as impersonator).
pub fn actor(user: &AuthedUser) -> HistoryActor {
    HistoryActor {
        user_id: Some(user.id.to_string()),
        impersonator_id: user.impersonator_id(),
    }
}

pub fn forbidden_code(code: &str, params: Value) -> ForgaError {
    ForgaError::new(StatusCode::FORBIDDEN, code).with_params(params)
}

pub fn bad(code: &str, params: Value) -> ForgaError {
    ForgaError::bad_request(code).with_params(params)
}

pub fn conflict(code: &str, params: Value) -> ForgaError {
    ForgaError::conflict(code).with_params(params)
}

/// `auth.forbidden` naming several permissions (any of them would do).
pub fn forbidden_any(permissions: &[&str]) -> ForgaError {
    let mut error = ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden");
    error.body.permissions = Some(permissions.iter().map(|p| p.to_string()).collect());
    error
}

/// The stored report with everything the access rules and the workflow need.
#[derive(Debug, Clone)]
pub struct ReportRow {
    pub id: Uuid,
    pub incident_id: Uuid,
    pub department_id: Option<String>,
    pub unit: Option<String>,
    pub number: String,
    pub primary: bool,
    pub status: String,
    pub locked: bool,
    pub locked_by: Option<String>,
    pub author_person_id: Option<String>,
    pub managed_by: Option<String>,
    pub alarmed_at: DateTime<Utc>,
    pub acknowledgements: Value,
    pub version: i32,
}

pub const REPORT_COLS: &str = r#"id, incident_id, department_id, unit, number, "primary", status, locked, locked_by,
    author_person_id, managed_by, alarmed_at, acknowledgements, version"#;

impl ReportRow {
    pub fn from_row(r: &sqlx::postgres::PgRow) -> Self {
        Self {
            id: r.get("id"),
            incident_id: r.get("incident_id"),
            department_id: r.get("department_id"),
            unit: r.get("unit"),
            number: r.get("number"),
            primary: r.get("primary"),
            status: r.get("status"),
            locked: r.get("locked"),
            locked_by: r.get("locked_by"),
            author_person_id: r.get("author_person_id"),
            managed_by: r.get("managed_by"),
            alarmed_at: r.get("alarmed_at"),
            acknowledgements: r.get("acknowledgements"),
            version: r.get("version"),
        }
    }

    pub fn released(&self) -> bool {
        self.status.starts_with("released")
    }
}

/// Department reports: readers of the department. Unit reports: brigade-wide readers of incident reports and those
/// with a permission of the unit. Releasers read all reports.
pub fn can_read(user: &AuthedUser, department_id: Option<&str>, unit: Option<&str>) -> bool {
    if is_brigade(user, RELEASE) {
        return true;
    }
    if let Some(department) = department_id {
        return can_in(user, READ, department);
    }
    let unit = get_unit(unit);
    is_brigade(user, READ)
        || unit.is_some_and(|u| {
            [u.read_permission, u.write_permission, u.review_permission]
                .iter()
                .any(|p| grant(user, p).is_some())
        })
}

/// Releasers write every report; writers of the department its reports; the writers of a unit its reports.
pub fn can_write(user: &AuthedUser, department_id: Option<&str>, unit: Option<&str>) -> bool {
    if is_brigade(user, RELEASE) {
        return true;
    }
    if let Some(department) = department_id {
        return can_in(user, WRITE, department);
    }
    get_unit(unit).is_some_and(|u| grant(user, u.write_permission).is_some())
}

/// Releasers (brigade) and pre-reviewers of the department (or of the unit) may return reports and remind authors.
pub fn can_review(user: &AuthedUser, department_id: Option<&str>, unit: Option<&str>) -> bool {
    if is_brigade(user, RELEASE) {
        return true;
    }
    if let Some(department) = department_id {
        return can_in(user, REVIEW, department);
    }
    get_unit(unit).is_some_and(|u| grant(user, u.review_permission).is_some())
}

impl ReportRow {
    pub fn can_read(&self, user: &AuthedUser) -> bool {
        can_read(user, self.department_id.as_deref(), self.unit.as_deref())
    }

    pub fn can_write(&self, user: &AuthedUser) -> bool {
        can_write(user, self.department_id.as_deref(), self.unit.as_deref())
    }

    pub fn can_review(&self, user: &AuthedUser) -> bool {
        can_review(user, self.department_id.as_deref(), self.unit.as_deref())
    }
}

/// "Injured"/"killed": the author of the report, releasers and holders of `incidents.injuries.read` for the
/// department (brigade-wide for reports of a unit).
pub fn can_see_injuries(user: &AuthedUser, report: &ReportRow) -> bool {
    if is_brigade(user, RELEASE) {
        return true;
    }
    if report.author_person_id.is_some() && user.person_id == report.author_person_id {
        return true;
    }
    match &report.department_id {
        Some(department) => can_in(user, INJURIES, department),
        None => is_brigade(user, INJURIES),
    }
}

/// The permission is held but locked behind the second factor (`stepUpAvailable`).
pub fn needs_step_up(user: &AuthedUser, department_id: Option<&str>) -> bool {
    match user.locked_permissions.get(INJURIES) {
        Some(Value::String(s)) if s == "brigade" => true,
        Some(Value::Array(items)) => department_id.is_some_and(|d| items.iter().any(|v| v.as_str() == Some(d))),
        _ => false,
    }
}

/// Released reports are changed by nobody: they are unlocked first. Otherwise releasers may edit; writers of the
/// department only drafts that are not locked.
pub fn assert_write(user: &AuthedUser, report: &ReportRow) -> ApiResult<()> {
    if report.released() {
        return Err(forbidden_code("incidents.reportReleased", json!({})));
    }
    if is_brigade(user, RELEASE) {
        return Ok(());
    }
    if !report.can_write(user) {
        let permission = if report.department_id.is_some() {
            WRITE
        } else {
            get_unit(report.unit.as_deref()).map(|u| u.write_permission).unwrap_or(RELEASE)
        };
        return Err(forbidden(permission));
    }
    if report.locked {
        return Err(forbidden_code(
            "incidents.reportLocked",
            json!({ "lockedBy": report.locked_by.clone().unwrap_or_default() }),
        ));
    }
    // After submitting, the author changes the report only once it is returned.
    if report.status != "draft" {
        return Err(forbidden_code("incidents.notDraft", json!({ "status": report.status })));
    }
    Ok(())
}

/// Parallel operation (setting `externalLeading`): reports of the MP-Feuer import are changed in MP-Feuer.
pub async fn led_externally(pool: &PgPool, managed_by: &Option<String>) -> ApiResult<bool> {
    if managed_by.as_deref() != Some("mp-feuer") {
        return Ok(false);
    }
    Ok(settings(pool).await?.get("externalLeading").and_then(Value::as_str) == Some("mp-feuer"))
}

pub async fn assert_not_led(pool: &PgPool, report: &ReportRow) -> ApiResult<()> {
    if led_externally(pool, &report.managed_by).await? {
        return Err(conflict("incidents.ledByMpFeuer", json!({})));
    }
    Ok(())
}

/// Setting `statisticsRequired` (default on): the primary report of an incident with a counted keyword is released only
/// with statistics features. Settings stored before the key existed keep the default.
pub fn statistics_required(settings: &Value) -> bool {
    settings.get("statisticsRequired").and_then(Value::as_bool) != Some(false)
}

/// Section `incidents.general` of the settings.
///
/// Nest `ReportContextLoader.settingsOnly` (decision E4): while compensation is active and has
/// statute `incidentRates`, overlay `rates` / `rounding` / `minimumHours` from `compensation.general`.
pub async fn settings(pool: &PgPool) -> ApiResult<Value> {
    let mut settings: Value =
        sqlx::query_scalar(r#"select value from core.setting where section = 'incidents.general'"#)
            .fetch_optional(pool)
            .await?
            .unwrap_or(json!({}));
    merge_compensation_statute(pool, &mut settings).await?;
    Ok(settings)
}

/// Nest `ItemsService.incidentRates` via `COMPENSATION_STATUTE`: empty statute rates keep incidents' own rates.
async fn merge_compensation_statute(pool: &PgPool, settings: &mut Value) -> ApiResult<()> {
    if forga_core::modules_api::load_inactive(pool)
        .await
        .contains("compensation")
    {
        return Ok(());
    }
    let comp: Value = sqlx::query_scalar(r#"select value from core.setting where section = 'compensation.general'"#)
        .fetch_optional(pool)
        .await?
        .unwrap_or(json!({}));
    let rates = comp.get("incidentRates").and_then(Value::as_array);
    if !rates.is_some_and(|r| !r.is_empty()) {
        return Ok(());
    }
    if let Some(obj) = settings.as_object_mut() {
        if let Some(rates) = comp.get("incidentRates") {
            obj.insert("rates".into(), rates.clone());
        }
        if let Some(rounding) = comp.get("incidentRounding") {
            obj.insert("rounding".into(), rounding.clone());
        }
        if let Some(minimum) = comp.get("incidentMinimumHours") {
            obj.insert("minimumHours".into(), minimum.clone());
        }
    }
    Ok(())
}

/// The report for a reader (unknown or not readable: 404), locked for update in the transaction.
pub async fn load_report(conn: &mut PgConnection, user: &AuthedUser, id: &str) -> ApiResult<ReportRow> {
    let id = Uuid::parse_str(id).map_err(|_| ForgaError::not_found())?;
    let sql = format!("select {REPORT_COLS} from incidents.report where id = $1 for update");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id).fetch_optional(conn).await?;
    let Some(row) = row else { return Err(ForgaError::not_found()) };
    let report = ReportRow::from_row(&row);
    if !report.can_read(user) {
        return Err(ForgaError::not_found());
    }
    Ok(report)
}

/// Incidents the user may read: brigade-wide readers and releasers, else those with a readable report.
pub fn incident_visible(user: &AuthedUser, reports: &[ReportRow]) -> bool {
    is_brigade(user, READ) || is_brigade(user, RELEASE) || reports.iter().any(|r| r.can_read(user))
}

pub async fn incident_reports(conn: &mut PgConnection, incident_id: Uuid) -> ApiResult<Vec<ReportRow>> {
    let sql = format!("select {REPORT_COLS} from incidents.report where incident_id = $1 order by number");
    Ok(sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(incident_id)
        .fetch_all(conn)
        .await?
        .iter()
        .map(ReportRow::from_row)
        .collect())
}

/// The report owning the incident data: the primary report, else the first department report, else any.
pub fn incident_owner(reports: &[ReportRow]) -> Option<&ReportRow> {
    reports
        .iter()
        .find(|r| r.primary)
        .or_else(|| reports.iter().find(|r| r.department_id.is_some()))
        .or_else(|| reports.first())
}

#[derive(Debug, PartialEq, Eq)]
pub enum StatisticsAccess {
    Write,
    Submitted,
    None,
}

/// Who changes the statistics of an incident (apart from a closed year): releasers always, writers of a report of
/// the incident while one of those reports is an unlocked draft.
pub fn statistics_access(user: &AuthedUser, reports: &[(Option<String>, Option<String>, String, bool)]) -> StatisticsAccess {
    if is_brigade(user, RELEASE) {
        return StatisticsAccess::Write;
    }
    let own: Vec<_> = reports
        .iter()
        .filter(|(department, unit, _, _)| can_write(user, department.as_deref(), unit.as_deref()))
        .collect();
    if own.is_empty() {
        return StatisticsAccess::None;
    }
    if own.iter().any(|(_, _, status, locked)| status == "draft" && !locked) {
        StatisticsAccess::Write
    } else {
        StatisticsAccess::Submitted
    }
}

/// "30 Jahre aufbewahren (Sonderfall)": releasers, holders of `incidents.costs` and the writers of the primary report.
/// While the incident is released for billing, costs, notes and the retention mark stay as they are (the notice rests
/// on them). Only those who may take the release back (`incidents.reports.unlock` or the releasers, as for unlocking a
/// locked report) still change them.
pub fn may_change_after_release(user: &AuthedUser) -> bool {
    AuthState::can(user, UNLOCK) || is_brigade(user, RELEASE)
}

pub fn may_mark_retention(user: &AuthedUser, reports: &[ReportRow]) -> bool {
    if is_brigade(user, RELEASE) || AuthState::can(user, COSTS) {
        return true;
    }
    incident_owner(reports).is_some_and(|owner| owner.can_write(user))
}

pub fn covers(grant: Option<Grant>, department_id: &str) -> bool {
    grant.is_some_and(|g| g.covers(department_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plain_user() -> AuthedUser {
        AuthedUser {
            id: Uuid::nil(),
            username: "user".into(),
            display_name: "User".into(),
            person_id: None,
            language: "de".into(),
            email: None,
            receive_digest: false,
            hidden_tasks: Value::Null,
            permissions: Default::default(),
            elevated_until: None,
            session_persistent: false,
            mfa_enrolled: false,
            password_hash_present: false,
            oidc_subject: None,
            locked_permissions: Default::default(),
            session_id: None,
            idle_minutes: None,
            impersonator: None,
            via_token: false,
        }
    }

    fn locked(grant: Value) -> AuthedUser {
        let mut user = plain_user();
        user.locked_permissions.insert(INJURIES.to_string(), grant);
        user
    }

    /// Nest `needsStepUp`: only where the permission waiting for the step-up covers the department.
    #[test]
    fn the_step_up_helps_only_where_the_locked_grant_covers_the_department() {
        let user = locked(json!(["ahornfeld"]));
        assert!(needs_step_up(&user, Some("ahornfeld")));
        assert!(!needs_step_up(&user, Some("weidenhain")));
        assert!(!needs_step_up(&user, None));
        assert!(needs_step_up(&locked(json!("brigade")), Some("weidenhain")));
        assert!(!needs_step_up(&plain_user(), Some("ahornfeld")));
    }
}
