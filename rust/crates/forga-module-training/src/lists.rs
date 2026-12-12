//! Nest `TrainingLists` – ListRegistry templates.

use std::collections::{HashMap, HashSet};

use forga_core::access::{can_in, grant, Grant};
use forga_core::lists::{
    list_column, list_param, list_param_required, list_title, meta_from_catalog,
    register_choice_parameter, register_list, ListData, ListParamDef,
};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

const READ: &str = "training.read";

fn visible_depts(user: &forga_core::auth::AuthedUser) -> Option<Option<Vec<String>>> {
    match grant(user, READ) {
        Some(Grant::Brigade) => Some(None),
        Some(Grant::Departments(ids)) if !ids.is_empty() => Some(Some(ids)),
        _ => None,
    }
}

fn this_year() -> i32 {
    chrono::Utc::now()
        .with_timezone(&chrono_tz::Europe::Berlin)
        .format("%Y")
        .to_string()
        .parse()
        .unwrap_or(2026)
}

fn period(params: &Value) -> (String, String) {
    let year = this_year();
    let from = params
        .get("from")
        .and_then(Value::as_str)
        .unwrap_or(&format!("{year}-01-01"))
        .to_string();
    let to = params
        .get("to")
        .and_then(Value::as_str)
        .unwrap_or(&format!("{year}-12-31"))
        .to_string();
    (from, to)
}

fn date_time(dt: chrono::DateTime<chrono::Utc>, language: &str) -> String {
    let berlin = dt.with_timezone(&chrono_tz::Europe::Berlin);
    if language == "en" {
        berlin.format("%d/%m/%Y, %H:%M").to_string()
    } else {
        // de-DE `dateStyle: 'short'`: two-digit year.
        berlin.format("%d.%m.%y, %H:%M").to_string()
    }
}

fn hours(from: chrono::DateTime<chrono::Utc>, to: chrono::DateTime<chrono::Utc>) -> f64 {
    let h = (to - from).num_seconds() as f64 / 3_600.0;
    (h * 10.0).round() / 10.0
}

async fn type_names(auth: &forga_core::auth::AuthState, language: &str) -> forga_core::error::ApiResult<HashMap<String, String>> {
    Ok(sqlx::query(r#"select key, name from training.session_type"#)
        .fetch_all(&auth.db.pool)
        .await?
        .into_iter()
        .map(|r| {
            let key: String = r.get("key");
            let name: Value = r.get("name");
            let label = name
                .get(language)
                .or_else(|| name.get("de"))
                .and_then(Value::as_str)
                .unwrap_or(&key)
                .to_string();
            (key, label)
        })
        .collect())
}

async fn type_counts(auth: &forga_core::auth::AuthState) -> forga_core::error::ApiResult<HashMap<String, bool>> {
    Ok(sqlx::query(r#"select key, counts_for_participation from training.session_type"#)
        .fetch_all(&auth.db.pool)
        .await?
        .into_iter()
        .map(|r| (r.get("key"), r.get("counts_for_participation")))
        .collect())
}

async fn dept_labels(auth: &forga_core::auth::AuthState) -> forga_core::error::ApiResult<(HashMap<String, String>, HashMap<String, String>)> {
    let rows = sqlx::query(r#"select id::text as id, name, short_name from masterdata.department"#)
        .fetch_all(&auth.db.pool)
        .await?;
    let mut names = HashMap::new();
    let mut shorts = HashMap::new();
    for r in rows {
        let id: String = r.get("id");
        let name: String = r.get("name");
        let short: Option<String> = r.get("short_name");
        shorts.insert(
            id.clone(),
            short.filter(|s| !s.is_empty()).unwrap_or_else(|| name.clone()),
        );
        names.insert(id, name);
    }
    Ok((names, shorts))
}

async fn station_names(auth: &forga_core::auth::AuthState) -> forga_core::error::ApiResult<HashMap<String, String>> {
    Ok(sqlx::query(r#"select id::text as id, name from masterdata.station"#)
        .fetch_all(&auth.db.pool)
        .await?
        .into_iter()
        .map(|r| (r.get("id"), r.get("name")))
        .collect())
}

async fn person_names(auth: &forga_core::auth::AuthState, ids: &[String]) -> forga_core::error::ApiResult<HashMap<String, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let restricted = forga_core::privacy::restricted_ids(&auth.db.pool, Some(ids)).await?;
    Ok(sqlx::query(
        r#"select id::text as id, last_name, first_name from masterdata.person where id::text = any($1)"#,
    )
    .bind(ids)
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .filter(|r| !restricted.contains(&r.get::<String, _>("id")))
    .map(|r| {
        (
            r.get("id"),
            format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
        )
    })
    .collect())
}

async fn load_sessions(
    auth: &forga_core::auth::AuthState,
    user: &forga_core::auth::AuthedUser,
    from: &str,
    to: &str,
    department_id: Option<&str>,
) -> forga_core::error::ApiResult<Vec<sqlx::postgres::PgRow>> {
    let Some(visible) = visible_depts(user) else {
        return Ok(vec![]);
    };
    let rows = sqlx::query(
        r#"select id, type, title, topic, starts_at, ends_at, station_id, department_ids,
                  responsible_person_id, instructor_ids, status
           from training.session
           where starts_at >= ($1::date at time zone 'Europe/Berlin')
             and starts_at < (($2::date + 1) at time zone 'Europe/Berlin')
             and ($3::text is null or $3 = any(department_ids))
             and ($4::text[] is null or department_ids && $4)
           order by starts_at"#,
    )
    .bind(from)
    .bind(to)
    .bind(department_id)
    .bind(visible.as_ref())
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|r| {
            let depts: Vec<String> = r.get("department_ids");
            depts.iter().any(|d| can_in(user, READ, d)) || depts.is_empty()
        })
        .collect())
}

/// Registers training list templates.
pub fn register_lists() {
    register_schedule();
    register_service_book();
    register_participation();
    register_participants();
    register_signatures();
    register_instructor_hours();
    register_session_choices();
}

fn register_session_choices() {
    async fn session_options(
        auth: forga_core::auth::AuthState,
        user: forga_core::auth::AuthedUser,
        query: String,
        language: String,
    ) -> forga_core::error::ApiResult<Value> {
        let today = chrono::Utc::now();
        let from = (today - chrono::Duration::days(365))
            .with_timezone(&chrono_tz::Europe::Berlin)
            .format("%Y-%m-%d")
            .to_string();
        let to = (today + chrono::Duration::days(90))
            .with_timezone(&chrono_tz::Europe::Berlin)
            .format("%Y-%m-%d")
            .to_string();
        let sessions = load_sessions(&auth, &user, &from, &to, None).await?;
        let words: Vec<String> = query
            .split_whitespace()
            .filter(|w| !w.is_empty())
            .map(|w| w.to_lowercase())
            .collect();
        let mut options = Vec::new();
        for r in sessions.into_iter().rev() {
            let title: String = r.get("title");
            if !words.is_empty() && !words.iter().all(|w| title.to_lowercase().contains(w)) {
                continue;
            }
            let starts: chrono::DateTime<chrono::Utc> = r.get("starts_at");
            options.push(json!({
                "value": r.get::<Uuid, _>("id").to_string(),
                "label": title,
                "description": date_time(starts, &language),
            }));
            if options.len() >= 50 {
                break;
            }
        }
        Ok(Value::Array(options))
    }
    register_choice_parameter("training.participants", "sessionId", session_options);
    register_choice_parameter("training.signatures", "sessionId", session_options);
}

fn register_schedule() {
    let meta = meta_from_catalog("training.schedule", READ, true)
        .expect("catalog")
        .with_orientation("landscape")
        .with_parameters(vec![
            list_param("year", "Jahr", "Year", "year"),
            list_param("departmentId", "Abteilung", "Department", "department"),
        ]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("date", "Datum", "Date", Some(1.3), None),
        list_column("time", "Zeit", "Time", None, None),
        list_column("type", "Art", "Type", None, None),
        list_column("title", "Thema", "Topic", Some(2.5), None),
        list_column("place", "Ort", "Place", Some(1.3), None),
        list_column("departments", "Abteilungen", "Departments", Some(1.2), None),
        list_column("responsible", "Verantwortlich", "Responsible", Some(1.5), None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let year = params
                .get("year")
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                .map(|y| y as i32)
                .unwrap_or_else(this_year);
            let from = format!("{year}-01-01");
            let to = format!("{year}-12-31");
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let sessions = load_sessions(&auth, &user, &from, &to, department_id).await?;
            let types = type_names(&auth, &language).await?;
            let (dept_names, dept_shorts) = dept_labels(&auth).await?;
            let stations = station_names(&auth).await?;
            let responsible_ids: Vec<String> = sessions
                .iter()
                .filter_map(|r| r.get::<Option<String>, _>("responsible_person_id"))
                .collect();
            let names = person_names(&auth, &responsible_ids).await?;
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = sessions
                .into_iter()
                .map(|r| {
                    let starts: chrono::DateTime<chrono::Utc> = r.get("starts_at");
                    let ends: chrono::DateTime<chrono::Utc> = r.get("ends_at");
                    let berlin_s = starts.with_timezone(&chrono_tz::Europe::Berlin);
                    let berlin_e = ends.with_timezone(&chrono_tz::Europe::Berlin);
                    let typ: String = r.get("type");
                    let title: String = r.get("title");
                    let topic: String = r.get("topic");
                    let depts: Vec<String> = r.get("department_ids");
                    let station: Option<String> = r.get("station_id");
                    let resp: Option<String> = r.get("responsible_person_id");
                    if let Some(ref id) = resp {
                        if names.contains_key(id) {
                            person_ids.push(id.clone());
                        }
                    }
                    let date = if language == "en" {
                        berlin_s.format("%a %d/%m/%Y").to_string()
                    } else {
                        // de-DE short weekday with period: "Fr., 09.01.2026".
                        use chrono::Datelike;
                        let weekday = ["Mo.", "Di.", "Mi.", "Do.", "Fr.", "Sa.", "So."][berlin_s.weekday().num_days_from_monday() as usize];
                        format!("{weekday}, {}", berlin_s.format("%d.%m.%Y"))
                    };
                    let title_text = [title.as_str(), topic.as_str()]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(": ");
                    let departments = depts
                        .iter()
                        .map(|d| dept_shorts.get(d).cloned().unwrap_or_default())
                        .collect::<Vec<_>>()
                        .join(", ");
                    json!({
                        "date": date,
                        "time": format!("{} – {}", berlin_s.format("%H:%M"), berlin_e.format("%H:%M")),
                        "type": types.get(&typ).cloned().unwrap_or(typ),
                        "title": title_text,
                        "place": station.as_ref().and_then(|s| stations.get(s)).cloned().unwrap_or_default(),
                        "departments": departments,
                        "responsible": resp.as_ref().and_then(|id| names.get(id)).cloned().unwrap_or_default(),
                    })
                })
                .collect();
            let subtitle = match department_id.and_then(|d| dept_names.get(d)) {
                Some(d) => format!("{year} · {d}"),
                None => year.to_string(),
            };
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(subtitle),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_service_book() {
    let meta = meta_from_catalog("training.service-book", READ, true)
        .expect("catalog")
        .with_orientation("landscape")
        .with_parameters(period_params());
    let name = meta.name.clone();
    let columns = json!([
        list_column("date", "Datum", "Date", None, None),
        list_column("type", "Art", "Type", None, None),
        list_column("title", "Titel", "Title", Some(1.5), None),
        list_column("topic", "Thema", "Topic", Some(2.0), None),
        list_column("instructors", "Ausbilder", "Instructors", Some(1.5), None),
        list_column("present", "Teilnehmer", "Participants", Some(0.8), Some("right")),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let (from, to) = period(&params);
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let sessions = load_sessions(&auth, &user, &from, &to, department_id).await?;
            let types = type_names(&auth, &language).await?;
            let session_ids: Vec<Uuid> = sessions.iter().map(|r| r.get("id")).collect();
            let mut present_by: HashMap<Uuid, i64> = HashMap::new();
            if !session_ids.is_empty() {
                for r in sqlx::query(
                    r#"select session_id, count(*)::bigint as n from training.attendance
                       where session_id = any($1) and status = 'present' group by session_id"#,
                )
                .bind(&session_ids)
                .fetch_all(&auth.db.pool)
                .await?
                {
                    present_by.insert(r.get("session_id"), r.get("n"));
                }
            }
            let instructor_ids: Vec<String> = sessions
                .iter()
                .flat_map(|r| r.get::<Vec<String>, _>("instructor_ids"))
                .collect();
            let names = person_names(&auth, &instructor_ids).await?;
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = sessions
                .into_iter()
                .map(|r| {
                    let id: Uuid = r.get("id");
                    let starts: chrono::DateTime<chrono::Utc> = r.get("starts_at");
                    let typ: String = r.get("type");
                    let instructors: Vec<String> = r.get("instructor_ids");
                    for i in &instructors {
                        if names.contains_key(i) {
                            person_ids.push(i.clone());
                        }
                    }
                    json!({
                        "date": date_time(starts, &language),
                        "type": types.get(&typ).cloned().unwrap_or(typ),
                        "title": r.get::<String, _>("title"),
                        "topic": r.get::<String, _>("topic"),
                        "instructors": instructors.iter().filter_map(|id| names.get(id).cloned()).collect::<Vec<_>>().join("; "),
                        "present": present_by.get(&id).copied().unwrap_or(0),
                    })
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(format!("{from} – {to}")),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

/// A session counting for the participation, with its attendance (Nest `CountedSession`).
pub(crate) struct CountedSession {
    pub(crate) starts_at: chrono::DateTime<chrono::Utc>,
    pub(crate) ends_at: chrono::DateTime<chrono::Utc>,
    pub(crate) department_ids: Vec<String>,
    pub(crate) attendance: Vec<AttendanceIn>,
}

pub(crate) struct AttendanceIn {
    pub(crate) person_id: String,
    pub(crate) status: String,
    pub(crate) from: Option<chrono::DateTime<chrono::Utc>>,
    pub(crate) to: Option<chrono::DateTime<chrono::Utc>>,
}

/// One row of the participation (Nest `Participation`).
#[derive(Debug, PartialEq)]
pub(crate) struct ParticipationRow {
    pub(crate) person_id: String,
    pub(crate) department_id: Option<String>,
    pub(crate) sessions: i64,
    pub(crate) present: i64,
    pub(crate) excused: i64,
    pub(crate) rate: i64,
    pub(crate) hours: f64,
}

/// Nest `participation()`: the sessions that concern a person are those of the departments the person was a member of
/// on the day (only `department`, when given) plus those the person is listed in (e.g. as a guest).
pub(crate) fn participation_rows(
    sessions: &[CountedSession],
    members: &[MemberPeriods],
    to: &str,
    department: Option<&str>,
) -> Vec<ParticipationRow> {
    #[derive(Default)]
    struct Totals {
        sessions: i64,
        present: i64,
        excused: i64,
        hours: f64,
    }
    let mut by_person: HashMap<String, Totals> = HashMap::new();
    for session in sessions {
        let date = berlin_date(session.starts_at);
        let departments: Vec<&str> = match department {
            Some(filter) => vec![filter],
            None => session.department_ids.iter().map(String::as_str).collect(),
        };
        let mut concerned: HashSet<&str> = members
            .iter()
            .filter(|m| {
                m.periods.iter().any(|p| {
                    departments.contains(&p.department_id.as_str())
                        && p.from.as_str() <= date.as_str()
                        && p.to.as_deref().is_none_or(|t| t >= date.as_str())
                })
            })
            .map(|m| m.id.as_str())
            .collect();
        for a in &session.attendance {
            concerned.insert(a.person_id.as_str());
        }
        for person_id in concerned {
            by_person.entry(person_id.to_string()).or_default().sessions += 1;
        }
        for a in &session.attendance {
            let entry = by_person.entry(a.person_id.clone()).or_default();
            if a.status == "present" {
                entry.present += 1;
                entry.hours += hours(a.from.unwrap_or(session.starts_at), a.to.unwrap_or(session.ends_at));
            } else if a.status == "excused" {
                entry.excused += 1;
            }
        }
    }
    let by_id: HashMap<&str, &MemberPeriods> = members.iter().map(|m| (m.id.as_str(), m)).collect();
    by_person
        .into_iter()
        .map(|(person_id, t)| {
            let primary = by_id.get(person_id.as_str()).and_then(|m| {
                m.periods
                    .iter()
                    .filter(|p| p.primary && p.from.as_str() <= to)
                    .max_by(|a, b| a.from.cmp(&b.from))
            });
            let rate = if t.sessions > 0 { ((t.present as f64 / t.sessions as f64) * 100.0).round() as i64 } else { 0 };
            ParticipationRow {
                department_id: primary.map(|p| p.department_id.clone()),
                sessions: t.sessions,
                present: t.present,
                excused: t.excused,
                rate,
                hours: (t.hours * 10.0).round() / 10.0,
                person_id,
            }
        })
        .collect()
}

/// Nest `MemberPeriods` membership interval.
#[derive(Clone)]
pub(crate) struct MemberPeriod {
    pub(crate) from: String,
    pub(crate) to: Option<String>,
    pub(crate) department_id: String,
    pub(crate) primary: bool,
}

pub(crate) struct MemberPeriods {
    pub(crate) id: String,
    pub(crate) periods: Vec<MemberPeriod>,
}

/// Nest `directory.memberPeriods()` — Art. 18 restricted persons left out while privacy is active.
pub(crate) async fn member_periods(auth: &forga_core::auth::AuthState) -> forga_core::error::ApiResult<Vec<MemberPeriods>> {
    let not_restricted = forga_core::privacy::not_restricted_sql(&auth.db.pool, "p.id::text").await;
    let sql = format!(
        r#"select p.id::text as id, m."from"::text as "from", m."to"::text as "to",
                  m.department_id::text as department_id, m."primary" as is_primary
           from masterdata.person p
           join masterdata.membership m on m.person_id = p.id
           where p.anonymized_at is null
             {not_restricted}
           order by p.id, m."from""#
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).fetch_all(&auth.db.pool).await?;
    let mut by_id: HashMap<String, Vec<MemberPeriod>> = HashMap::new();
    for r in rows {
        by_id.entry(r.get("id")).or_default().push(MemberPeriod {
            from: r.get("from"),
            to: r.get("to"),
            department_id: r.get("department_id"),
            primary: r.get("is_primary"),
        });
    }
    Ok(by_id
        .into_iter()
        .map(|(id, periods)| MemberPeriods { id, periods })
        .collect())
}

fn berlin_date(dt: chrono::DateTime<chrono::Utc>) -> String {
    dt.with_timezone(&chrono_tz::Europe::Berlin)
        .format("%Y-%m-%d")
        .to_string()
}

fn period_params() -> Vec<ListParamDef> {
    vec![
        list_param("from", "Von", "From", "date"),
        list_param("to", "Bis", "To", "date"),
        list_param("departmentId", "Abteilung", "Department", "department"),
    ]
}

fn register_participation() {
    let meta = meta_from_catalog("training.participation", READ, true)
        .expect("catalog")
        .with_parameters(period_params());
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", Some(1.2), None),
        list_column("sessions", "Dienste", "Sessions", Some(0.8), Some("right")),
        list_column("present", "anwesend", "present", Some(1.0), Some("right")),
        list_column("excused", "entschuldigt", "excused", Some(1.0), Some("right")),
        list_column("rate", "Quote %", "Rate %", Some(1.0), Some("right")),
        list_column("hours", "Stunden", "Hours", Some(1.0), Some("right")),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let (from, to) = period(&params);
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let sessions = load_sessions(&auth, &user, &from, &to, department_id).await?;
            let counts = type_counts(&auth).await?;
            let counted: Vec<_> = sessions
                .into_iter()
                .filter(|r| {
                    let status: String = r.get("status");
                    let typ: String = r.get("type");
                    status != "planned" && counts.get(&typ).copied().unwrap_or(true)
                })
                .collect();
            let counted_sessions = counted.len();
            let session_ids: Vec<Uuid> = counted.iter().map(|r| r.get("id")).collect();
            let members = member_periods(&auth).await?;
            let mut attendance_by_session: HashMap<Uuid, Vec<AttendanceIn>> = HashMap::new();
            if !session_ids.is_empty() {
                let attendance = sqlx::query(
                    r#"select a.session_id, a.person_id, a.status, a."from", a."to"
                       from training.attendance a where a.session_id = any($1)"#,
                )
                .bind(&session_ids)
                .fetch_all(&auth.db.pool)
                .await?;
                for a in attendance {
                    attendance_by_session.entry(a.get("session_id")).or_default().push(AttendanceIn {
                        person_id: a.get("person_id"),
                        status: a.get("status"),
                        from: a.get("from"),
                        to: a.get("to"),
                    });
                }
            }
            let counted_inputs: Vec<CountedSession> = counted
                .iter()
                .map(|session| CountedSession {
                    starts_at: session.get("starts_at"),
                    ends_at: session.get("ends_at"),
                    department_ids: session.get("department_ids"),
                    attendance: attendance_by_session.remove(&session.get::<Uuid, _>("id")).unwrap_or_default(),
                })
                .collect();
            let computed = participation_rows(&counted_inputs, &members, &to, department_id);
            let ids: Vec<String> = computed.iter().map(|r| r.person_id.clone()).collect();
            let names = person_names(&auth, &ids).await?;
            let (_, shorts) = dept_labels(&auth).await?;
            let mut rows: Vec<Value> = computed
                .into_iter()
                .filter(|r| names.contains_key(&r.person_id))
                .map(|r| {
                    let dept = r.department_id.as_deref().unwrap_or("");
                    json!({
                        "name": names.get(&r.person_id).cloned().unwrap_or_default(),
                        "department": shorts.get(dept).cloned().unwrap_or_default(),
                        "sessions": r.sessions,
                        "present": r.present,
                        "excused": r.excused,
                        "rate": r.rate as f64,
                        "hours": r.hours,
                    })
                })
                .collect();
            rows.sort_by(|a, b| {
                a.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
            });
            let person_ids: Vec<String> = ids.into_iter().filter(|id| names.contains_key(id)).collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(format!("{from} – {to} · {counted_sessions}")),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_participants() {
    let meta = meta_from_catalog("training.participants", READ, true)
        .expect("catalog")
        .with_parameters(vec![list_param_required("sessionId", "Dienst", "Session", "choice")]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("status", "Status", "Status", None, None),
        list_column("role", "Funktion", "Role", None, None),
        list_column("ba", "Atemschutz", "BA", Some(0.8), Some("center")),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
                return empty(&name, &language, columns);
            };
            let Ok(uuid) = Uuid::parse_str(session_id) else {
                return empty(&name, &language, columns);
            };
            let session = sqlx::query(
                r#"select title, starts_at, department_ids from training.session where id = $1"#,
            )
            .bind(uuid)
            .fetch_optional(&auth.db.pool)
            .await?;
            let Some(session) = session else {
                return empty(&name, &language, columns);
            };
            let depts: Vec<String> = session.get("department_ids");
            if !depts.iter().any(|d| can_in(&user, READ, d)) && visible_depts(&user).is_none_or(|v| v.is_some()) {
                // Brigade grant already covered by can_in for each dept; if no dept match and not brigade → empty.
                if grant(&user, READ) != Some(Grant::Brigade) {
                    return empty(&name, &language, columns);
                }
            }
            let attendance = sqlx::query(
                r#"select person_id, status, role, breathing_apparatus from training.attendance where session_id = $1"#,
            )
            .bind(uuid)
            .fetch_all(&auth.db.pool)
            .await?;
            let ids: Vec<String> = attendance.iter().map(|r| r.get("person_id")).collect();
            let names = person_names(&auth, &ids).await?;
            let status_label = |s: &str| -> String {
                match (s, language.as_str()) {
                    ("present", "en") => "present".into(),
                    ("present", _) => "anwesend".into(),
                    ("excused", "en") => "excused".into(),
                    ("excused", _) => "entschuldigt".into(),
                    ("absent", "en") => "absent".into(),
                    _ => "unentschuldigt".into(),
                }
            };
            let mut rows: Vec<Value> = attendance
                .into_iter()
                .filter(|r| names.contains_key(&r.get::<String, _>("person_id")))
                .map(|r| {
                    let pid: String = r.get("person_id");
                    let status: String = r.get("status");
                    json!({
                        "name": names.get(&pid).cloned().unwrap_or_default(),
                        "status": status_label(&status),
                        "role": r.get::<Option<String>, _>("role").unwrap_or_default(),
                        "ba": r.get::<bool, _>("breathing_apparatus"),
                    })
                })
                .collect();
            rows.sort_by(|a, b| {
                a.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
            });
            let starts: chrono::DateTime<chrono::Utc> = session.get("starts_at");
            let title: String = session.get("title");
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(format!("{title} · {}", date_time(starts, &language))),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(ids.into_iter().filter(|id| names.contains_key(id)).collect()),
            })
        }
    });
}

fn register_signatures() {
    let meta = meta_from_catalog("training.signatures", READ, true)
        .expect("catalog")
        .with_signature_column()
        .with_parameters(vec![list_param_required("sessionId", "Dienst", "Session", "choice")]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", None, None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
                return empty(&name, &language, columns);
            };
            let Ok(uuid) = Uuid::parse_str(session_id) else {
                return empty(&name, &language, columns);
            };
            let session = sqlx::query(
                r#"select title, starts_at, department_ids from training.session where id = $1"#,
            )
            .bind(uuid)
            .fetch_optional(&auth.db.pool)
            .await?;
            let Some(session) = session else {
                return empty(&name, &language, columns);
            };
            let depts: Vec<String> = session.get("department_ids");
            if grant(&user, READ) != Some(Grant::Brigade)
                && !depts.iter().any(|d| can_in(&user, READ, d))
            {
                return empty(&name, &language, columns);
            }
            let starts: chrono::DateTime<chrono::Utc> = session.get("starts_at");
            let date = starts
                .with_timezone(&chrono_tz::Europe::Berlin)
                .format("%Y-%m-%d")
                .to_string();
            let not_restricted =
                forga_core::privacy::not_restricted_sql(&auth.db.pool, "p.id::text").await;
            let members_sql = format!(
                r#"select p.id::text as id, p.last_name, p.first_name,
                          (select m.department_id::text from masterdata.membership m
                             where m.person_id = p.id
                               and m."from"::text <= $1 and (m."to" is null or m."to"::text >= $1)
                             order by m."primary" desc, m."from" desc limit 1) as department_id
                   from masterdata.person p
                   where p.anonymized_at is null
                     and p.status in ('active', 'probation', 'youth')
                     {not_restricted}
                     and exists (
                       select 1 from masterdata.membership m
                       where m.person_id = p.id
                         and m."from"::text <= $1 and (m."to" is null or m."to"::text >= $1)
                         and m.department_id::text = any($2)
                     )
                   order by p.last_name, p.first_name"#
            );
            let members = sqlx::query(sqlx::AssertSqlSafe(members_sql.as_str()))
                .bind(&date)
                .bind(&depts)
                .fetch_all(&auth.db.pool)
                .await?;
            let (_, shorts) = dept_labels(&auth).await?;
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = members
                .into_iter()
                .map(|r| {
                    let id: String = r.get("id");
                    person_ids.push(id);
                    let dept = r.get::<Option<String>, _>("department_id").unwrap_or_default();
                    json!({
                        "name": format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                        "department": shorts.get(&dept).cloned().unwrap_or_default(),
                    })
                })
                .collect();
            let title: String = session.get("title");
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(format!("{title} · {}", date_time(starts, &language))),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_instructor_hours() {
    let meta = meta_from_catalog("training.instructor-hours", READ, true)
        .expect("catalog")
        .with_parameters(period_params());
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("sessions", "Dienste", "Sessions", Some(1.0), Some("right")),
        list_column("hours", "Stunden", "Hours", Some(1.0), Some("right")),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let (from, to) = period(&params);
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let sessions = load_sessions(&auth, &user, &from, &to, department_id).await?;
            let mut totals: HashMap<String, (i64, f64)> = HashMap::new();
            for r in sessions {
                let status: String = r.get("status");
                if status == "planned" {
                    continue;
                }
                let starts: chrono::DateTime<chrono::Utc> = r.get("starts_at");
                let ends: chrono::DateTime<chrono::Utc> = r.get("ends_at");
                let h = hours(starts, ends);
                for id in r.get::<Vec<String>, _>("instructor_ids") {
                    let t = totals.entry(id).or_default();
                    t.0 += 1;
                    t.1 += h;
                }
            }
            let ids: Vec<String> = totals.keys().cloned().collect();
            let names = person_names(&auth, &ids).await?;
            let mut rows: Vec<Value> = totals
                .into_iter()
                .filter(|(id, _)| names.contains_key(id))
                .map(|(id, (sessions, h))| {
                    json!({
                        "name": names.get(&id).cloned().unwrap_or_default(),
                        "sessions": sessions,
                        "hours": (h * 10.0).round() / 10.0,
                    })
                })
                .collect();
            rows.sort_by(|a, b| {
                a.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
            });
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(format!("{from} – {to}")),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(ids.into_iter().filter(|id| names.contains_key(id)).collect()),
            })
        }
    });
}

fn empty(name: &Value, language: &str, columns: Value) -> forga_core::error::ApiResult<ListData> {
    Ok(ListData {
        title: list_title(name, language),
        subtitle: None,
        columns,
        rows: json!([]),
        personal_data: true,
        purpose: None,
        person_ids: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const A: &str = "00000000-0000-4000-8000-00000000000a";
    const B: &str = "00000000-0000-4000-8000-00000000000b";

    fn member(id: &str, department: &str, from: &str) -> MemberPeriods {
        MemberPeriods {
            id: id.into(),
            periods: vec![MemberPeriod { from: from.into(), to: None, department_id: department.into(), primary: true }],
        }
    }

    fn session(day: (i32, u32, u32), departments: &[&str], attendance: &[(&str, &str)]) -> CountedSession {
        CountedSession {
            starts_at: chrono::Utc.with_ymd_and_hms(day.0, day.1, day.2, 17, 0, 0).unwrap(),
            ends_at: chrono::Utc.with_ymd_and_hms(day.0, day.1, day.2, 19, 0, 0).unwrap(),
            department_ids: departments.iter().map(|d| d.to_string()).collect(),
            attendance: attendance
                .iter()
                .map(|(p, s)| AttendanceIn { person_id: p.to_string(), status: s.to_string(), from: None, to: None })
                .collect(),
        }
    }

    fn row<'a>(rows: &'a [ParticipationRow], id: &str) -> &'a ParticipationRow {
        rows.iter().find(|r| r.person_id == id).expect("row")
    }

    #[test]
    fn counts_only_the_sessions_of_the_own_departments_while_a_member() {
        let rows = participation_rows(
            &[
                session((2026, 2, 1), &[A], &[("anna", "present")]),
                session((2026, 3, 1), &[A], &[("anna", "excused")]),
                session((2026, 3, 2), &[B], &[("ben", "present")]),
                // Before Carl joined A.
                session((2026, 1, 15), &[A], &[]),
            ],
            &[member("anna", A, "2020-01-01"), member("ben", B, "2020-01-01"), member("carl", A, "2026-02-15")],
            "2026-12-31",
            None,
        );
        let anna = row(&rows, "anna");
        assert_eq!((anna.department_id.as_deref(), anna.sessions, anna.present, anna.excused, anna.rate), (Some(A), 3, 1, 1, 33));
        assert_eq!(anna.hours, 2.0);
        let ben = row(&rows, "ben");
        assert_eq!((ben.department_id.as_deref(), ben.sessions, ben.present, ben.rate), (Some(B), 1, 1, 100));
        let carl = row(&rows, "carl");
        assert_eq!((carl.sessions, carl.present, carl.rate), (1, 0, 0));
    }

    #[test]
    fn counts_a_session_a_guest_attended_for_the_guest() {
        let rows = participation_rows(&[session((2026, 2, 1), &[A], &[("ben", "present")])], &[member("ben", B, "2020-01-01")], "2026-12-31", None);
        assert_eq!(rows.len(), 1);
        let ben = row(&rows, "ben");
        assert_eq!((ben.sessions, ben.present, ben.rate), (1, 1, 100));
    }

    #[test]
    fn limits_the_members_to_the_chosen_department() {
        let rows = participation_rows(
            &[session((2026, 2, 1), &[A, B], &[])],
            &[member("anna", A, "2020-01-01"), member("ben", B, "2020-01-01")],
            "2026-12-31",
            Some(A),
        );
        assert_eq!(rows.iter().map(|r| r.person_id.as_str()).collect::<Vec<_>>(), vec!["anna"]);
    }
}
