//! The editable content of a report (Nest `ReportInput`) and saving it (Nest `ReportsService.save`,
//! `mergeBookings`, `recordRevision`, `applyContent`).
//!
//! Children (personnel, vehicles, involved parties, other agencies) are replaced as a whole on every save, like Nest
//! does with `removeAll()` and new entities; every deleted and created child writes a `core.history` entry whose
//! parent is the report.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use forga_core::access::{assert_version, is_brigade};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::history::{self, HistoryActor, HistoryParent};
use forga_core::validate::{invalid, parse_body};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Map, Value};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::access::{assert_not_led, bad, can_see_injuries, ReportRow, RELEASE};
use crate::units::get_unit;

pub const REPORT: &str = "incidents.report";
pub const PERSONNEL: &str = "incidents.report_personnel";
pub const VEHICLE: &str = "incidents.report_vehicle";
pub const PARTY: &str = "incidents.involved_party";
pub const AGENCY: &str = "incidents.other_agency";
/// Foreign keys of relations appear under the relation's name in the history (`incident`, `report`).
pub const REPORT_RENAMES: &[(&str, &str)] = &[("incidentId", "incident")];
pub const CHILD_RENAMES: &[(&str, &str)] = &[("reportId", "report")];

const REVISION_WINDOW_MINUTES: i64 = 10;
const MAX_REVISIONS: i64 = 50;

const BREATHING_DEVICES: &[&str] = &["compressed-air", "rebreather", "filter"];
const PARTY_ROLES: &[&str] = &["injured-party", "causer", "witness", "owner", "vehicle-keeper", "caller", "other"];
const WEATHER_CONDITIONS: &[&str] = &["rain", "snow", "ice", "storm", "heat", "thunderstorm", "fog"];

pub fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn iso_opt(at: Option<DateTime<Utc>>) -> Value {
    at.map(|a| json!(iso(a))).unwrap_or(Value::Null)
}

// ----- request bodies (zod `ReportInput`) -----

/// `datetime.nullable().optional()`: absent, `null` or a value.
fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimesBody {
    alarmed_at: String,
    #[serde(default)]
    departed_at: Option<String>,
    #[serde(default)]
    arrived_at: Option<String>,
    #[serde(default)]
    ended_at: Option<String>,
    returned_at: String,
}

#[derive(Deserialize)]
struct OverrideBody {
    amount: f64,
    reason: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersonnelBody {
    #[serde(default)]
    person_id: Option<String>,
    #[serde(default)]
    guest_name: String,
    #[serde(default)]
    vehicle_id: Option<String>,
    #[serde(default)]
    standby_station_id: Option<String>,
    #[serde(default)]
    function: Option<String>,
    #[serde(default)]
    breathing_apparatus: bool,
    #[serde(default)]
    breathing_minutes: Option<i64>,
    #[serde(default)]
    chemical_suit: bool,
    #[serde(default)]
    breathing_device: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    loss_of_earnings: bool,
    #[serde(default)]
    during_working_hours: bool,
    #[serde(default)]
    allowances: Vec<String>,
    #[serde(default)]
    compensation_override: Option<OverrideBody>,
    #[serde(default)]
    injured: bool,
    #[serde(default)]
    killed: bool,
    #[serde(default)]
    booked_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VehicleBody {
    vehicle_id: String,
    #[serde(default)]
    alarmed_at: Option<String>,
    #[serde(default)]
    departed_at: Option<String>,
    #[serde(default)]
    returned_at: Option<String>,
    #[serde(default)]
    kilometres: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartyBody {
    role: String,
    name: String,
    #[serde(default)]
    street: String,
    #[serde(default)]
    postal_code: String,
    #[serde(default)]
    city: String,
    #[serde(default)]
    phone: String,
    #[serde(default)]
    license_plate: String,
    #[serde(default)]
    notes: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgencyBody {
    organization: String,
    #[serde(default)]
    forces: Option<i64>,
    #[serde(default)]
    vehicles: Option<i64>,
    #[serde(default)]
    notes: String,
}

#[derive(Deserialize, Default)]
struct WeatherBody {
    #[serde(default)]
    influence: bool,
    #[serde(default)]
    conditions: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportBody {
    #[serde(default)]
    version: Option<i32>,
    #[serde(default, deserialize_with = "double_option")]
    bookings_known_at: Option<Option<String>>,
    #[serde(default)]
    end_confirmed: Option<bool>,
    #[serde(default)]
    author_person_id: Option<String>,
    #[serde(default)]
    times: Option<TimesBody>,
    #[serde(default)]
    situation: String,
    #[serde(default)]
    actions: String,
    #[serde(default)]
    cause: String,
    #[serde(default)]
    incident_commander: String,
    #[serde(default)]
    weather: WeatherBody,
    #[serde(default)]
    equipment: String,
    #[serde(default)]
    personnel: Vec<PersonnelBody>,
    #[serde(default)]
    vehicles: Vec<VehicleBody>,
    #[serde(default)]
    involved_parties: Vec<PartyBody>,
    #[serde(default)]
    other_agencies: Vec<AgencyBody>,
}

// ----- validated content -----

#[derive(Debug, Clone)]
pub struct Times {
    pub alarmed_at: DateTime<Utc>,
    pub departed_at: Option<DateTime<Utc>>,
    pub arrived_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub returned_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Personnel {
    pub person_id: Option<String>,
    pub guest_name: String,
    pub vehicle_id: Option<String>,
    pub standby_station_id: Option<String>,
    pub function: Option<String>,
    pub breathing_apparatus: bool,
    pub breathing_minutes: Option<i32>,
    pub chemical_suit: bool,
    pub breathing_device: Option<String>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub loss_of_earnings: bool,
    pub during_working_hours: bool,
    pub allowances: Vec<String>,
    pub compensation_override: Option<(f64, String)>,
    pub injured: bool,
    pub killed: bool,
    pub booked_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct VehicleEntry {
    pub vehicle_id: String,
    pub alarmed_at: Option<DateTime<Utc>>,
    pub departed_at: Option<DateTime<Utc>>,
    pub returned_at: Option<DateTime<Utc>>,
    pub kilometres: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct Party {
    pub role: String,
    pub name: String,
    pub street: String,
    pub postal_code: String,
    pub city: String,
    pub phone: String,
    pub license_plate: String,
    pub notes: String,
}

#[derive(Debug, Clone)]
pub struct Agency {
    pub organization: String,
    pub forces: Option<i32>,
    pub vehicles: Option<i32>,
    pub notes: String,
}

/// A validated report (Nest `ReportInput` after parsing).
#[derive(Debug, Clone)]
pub struct Content {
    pub version: Option<i32>,
    pub bookings_known_at: Option<Option<DateTime<Utc>>>,
    pub end_confirmed: Option<bool>,
    pub author_person_id: Option<String>,
    pub times: Times,
    pub situation: String,
    pub actions: String,
    pub cause: String,
    pub incident_commander: String,
    pub weather: Value,
    pub equipment: String,
    pub personnel: Vec<Personnel>,
    pub vehicles: Vec<VehicleEntry>,
    pub parties: Vec<Party>,
    pub agencies: Vec<Agency>,
}

fn datetime(path: &str, value: &str) -> ApiResult<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|_| invalid(path, "Invalid ISO datetime"))
}

pub fn datetime_opt(path: &str, value: &Option<String>) -> ApiResult<Option<DateTime<Utc>>> {
    value.as_deref().map(|v| datetime(path, v)).transpose()
}

pub fn uuid_text(path: &str, value: &str) -> ApiResult<String> {
    Uuid::parse_str(value)
        .map(|u| u.to_string())
        .map_err(|_| invalid(path, "Invalid UUID"))
}

fn uuid_opt(path: &str, value: &Option<String>) -> ApiResult<Option<String>> {
    value.as_deref().map(|v| uuid_text(path, v)).transpose()
}

fn count(path: &str, value: Option<i64>) -> ApiResult<Option<i32>> {
    match value {
        None => Ok(None),
        Some(n) if n >= 0 && n <= i64::from(i32::MAX) => Ok(Some(n as i32)),
        Some(n) if n < 0 => Err(invalid(path, "Too small: expected number to be >=0")),
        Some(_) => Err(invalid(path, "Invalid integer")),
    }
}

fn nonempty(path: &str, value: &str) -> ApiResult<String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(invalid(path, "Too small: expected string to have >=1 characters"));
    }
    Ok(value.to_string())
}

fn one_of(path: &str, value: &str, allowed: &[&str]) -> ApiResult<()> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(invalid(path, "Invalid option"))
    }
}

impl Content {
    /// Parses and validates a body (`ReportInput`; `ReportUpdate` needs the `version`).
    pub fn parse(body: Value) -> ApiResult<Self> {
        let body: ReportBody = parse_body(body)?;
        Self::validate(body)
    }

    pub fn validate(body: ReportBody) -> ApiResult<Self> {
        let times = match body.times {
            Some(t) => Times {
                alarmed_at: datetime("times.alarmedAt", &t.alarmed_at)?,
                departed_at: datetime_opt("times.departedAt", &t.departed_at)?,
                arrived_at: datetime_opt("times.arrivedAt", &t.arrived_at)?,
                ended_at: datetime_opt("times.endedAt", &t.ended_at)?,
                returned_at: datetime("times.returnedAt", &t.returned_at)?,
            },
            None => return Err(invalid("times", "Invalid input: expected object, received undefined")),
        };
        for (i, condition) in body.weather.conditions.iter().enumerate() {
            one_of(&format!("weather.conditions.{i}"), condition, WEATHER_CONDITIONS)?;
        }
        let mut personnel = Vec::new();
        for (i, p) in body.personnel.into_iter().enumerate() {
            let at = |field: &str| format!("personnel.{i}.{field}");
            let person_id = uuid_opt(&at("personId"), &p.person_id)?;
            let vehicle_id = uuid_opt(&at("vehicleId"), &p.vehicle_id)?;
            let standby = uuid_opt(&at("standbyStationId"), &p.standby_station_id)?;
            if let Some(device) = &p.breathing_device {
                one_of(&at("breathingDevice"), device, BREATHING_DEVICES)?;
            }
            let compensation_override = match p.compensation_override {
                Some(o) => {
                    if !o.amount.is_finite() || o.amount < 0.0 {
                        return Err(invalid(&at("compensationOverride.amount"), "Too small: expected number to be >=0"));
                    }
                    Some((o.amount, nonempty(&at("compensationOverride.reason"), &o.reason)?))
                }
                None => None,
            };
            if person_id.is_none() && p.guest_name.trim().is_empty() {
                return Err(invalid(&at("personId"), "Person or guest name required"));
            }
            if vehicle_id.is_some() && standby.is_some() {
                return Err(invalid(&at("standbyStationId"), "Vehicle or standby, not both"));
            }
            personnel.push(Personnel {
                person_id,
                guest_name: p.guest_name,
                vehicle_id,
                standby_station_id: standby,
                function: p.function,
                breathing_apparatus: p.breathing_apparatus,
                breathing_minutes: count(&at("breathingMinutes"), p.breathing_minutes)?,
                chemical_suit: p.chemical_suit,
                breathing_device: p.breathing_device,
                from: datetime_opt(&at("from"), &p.from)?,
                to: datetime_opt(&at("to"), &p.to)?,
                loss_of_earnings: p.loss_of_earnings,
                during_working_hours: p.during_working_hours,
                allowances: p.allowances,
                compensation_override,
                injured: p.injured,
                killed: p.killed,
                booked_at: datetime_opt(&at("bookedAt"), &p.booked_at)?,
            });
        }
        let mut vehicles = Vec::new();
        for (i, v) in body.vehicles.into_iter().enumerate() {
            let at = |field: &str| format!("vehicles.{i}.{field}");
            vehicles.push(VehicleEntry {
                vehicle_id: uuid_text(&at("vehicleId"), &v.vehicle_id)?,
                alarmed_at: datetime_opt(&at("alarmedAt"), &v.alarmed_at)?,
                departed_at: datetime_opt(&at("departedAt"), &v.departed_at)?,
                returned_at: datetime_opt(&at("returnedAt"), &v.returned_at)?,
                kilometres: count(&at("kilometres"), v.kilometres)?,
            });
        }
        let mut parties = Vec::new();
        for (i, p) in body.involved_parties.into_iter().enumerate() {
            one_of(&format!("involvedParties.{i}.role"), &p.role, PARTY_ROLES)?;
            parties.push(Party {
                role: p.role,
                name: nonempty(&format!("involvedParties.{i}.name"), &p.name)?,
                street: p.street,
                postal_code: p.postal_code,
                city: p.city,
                phone: p.phone,
                license_plate: p.license_plate,
                notes: p.notes,
            });
        }
        let mut agencies = Vec::new();
        for (i, a) in body.other_agencies.into_iter().enumerate() {
            agencies.push(Agency {
                organization: nonempty(&format!("otherAgencies.{i}.organization"), &a.organization)?,
                forces: count(&format!("otherAgencies.{i}.forces"), a.forces)?,
                vehicles: count(&format!("otherAgencies.{i}.vehicles"), a.vehicles)?,
                notes: a.notes,
            });
        }
        Ok(Self {
            version: body.version,
            bookings_known_at: match body.bookings_known_at {
                None => None,
                Some(None) => Some(None),
                Some(Some(v)) => Some(Some(datetime("bookingsKnownAt", &v)?)),
            },
            end_confirmed: body.end_confirmed,
            author_person_id: uuid_opt("authorPersonId", &body.author_person_id)?,
            times,
            situation: body.situation,
            actions: body.actions,
            cause: body.cause,
            incident_commander: body.incident_commander,
            weather: json!({ "influence": body.weather.influence, "conditions": body.weather.conditions }),
            equipment: body.equipment,
            personnel,
            vehicles,
            parties,
            agencies,
        })
    }

    /// The content as stored for undo (Nest: `ReportInput` without `version` and `bookingsKnownAt`).
    pub fn to_json(&self) -> Value {
        let mut times = Map::new();
        times.insert("alarmedAt".into(), json!(iso(self.times.alarmed_at)));
        times.insert("departedAt".into(), iso_opt(self.times.departed_at));
        times.insert("arrivedAt".into(), iso_opt(self.times.arrived_at));
        times.insert("endedAt".into(), iso_opt(self.times.ended_at));
        times.insert("returnedAt".into(), json!(iso(self.times.returned_at)));
        let mut out = Map::new();
        if let Some(confirmed) = self.end_confirmed {
            out.insert("endConfirmed".into(), json!(confirmed));
        }
        out.insert("authorPersonId".into(), json!(self.author_person_id));
        out.insert("times".into(), Value::Object(times));
        out.insert("situation".into(), json!(self.situation));
        out.insert("actions".into(), json!(self.actions));
        out.insert("cause".into(), json!(self.cause));
        out.insert("incidentCommander".into(), json!(self.incident_commander));
        out.insert("weather".into(), self.weather.clone());
        out.insert("equipment".into(), json!(self.equipment));
        out.insert(
            "personnel".into(),
            Value::Array(self.personnel.iter().map(personnel_json).collect()),
        );
        out.insert(
            "vehicles".into(),
            Value::Array(
                self.vehicles
                    .iter()
                    .map(|v| {
                        json!({
                            "vehicleId": v.vehicle_id,
                            "alarmedAt": iso_opt(v.alarmed_at),
                            "departedAt": iso_opt(v.departed_at),
                            "returnedAt": iso_opt(v.returned_at),
                            "kilometres": v.kilometres,
                        })
                    })
                    .collect(),
            ),
        );
        out.insert(
            "involvedParties".into(),
            Value::Array(
                self.parties
                    .iter()
                    .map(|p| {
                        json!({
                            "role": p.role, "name": p.name, "street": p.street, "postalCode": p.postal_code,
                            "city": p.city, "phone": p.phone, "licensePlate": p.license_plate, "notes": p.notes,
                        })
                    })
                    .collect(),
            ),
        );
        out.insert(
            "otherAgencies".into(),
            Value::Array(
                self.agencies
                    .iter()
                    .map(|a| json!({ "organization": a.organization, "forces": a.forces, "vehicles": a.vehicles, "notes": a.notes }))
                    .collect(),
            ),
        );
        Value::Object(out)
    }
}

fn personnel_json(p: &Personnel) -> Value {
    json!({
        "personId": p.person_id,
        "guestName": p.guest_name,
        "vehicleId": p.vehicle_id,
        "standbyStationId": p.standby_station_id,
        "function": p.function,
        "breathingApparatus": p.breathing_apparatus,
        "breathingMinutes": p.breathing_minutes,
        "chemicalSuit": p.chemical_suit,
        "breathingDevice": p.breathing_device,
        "from": iso_opt(p.from),
        "to": iso_opt(p.to),
        "lossOfEarnings": p.loss_of_earnings,
        "duringWorkingHours": p.during_working_hours,
        "allowances": p.allowances,
        "compensationOverride": p.compensation_override.as_ref().map(|(amount, reason)| json!({ "amount": amount, "reason": reason })),
        "injured": p.injured,
        "killed": p.killed,
        "bookedAt": iso_opt(p.booked_at),
    })
}

// ----- stored content -----

#[derive(Debug, Clone)]
pub struct StoredPersonnel {
    pub id: Uuid,
    pub entry: Personnel,
    pub booked_via: Option<String>,
    pub terminal_id: Option<String>,
    pub terminal_editable: bool,
}

pub async fn load_personnel(conn: &mut PgConnection, report_id: Uuid) -> ApiResult<Vec<StoredPersonnel>> {
    let rows = sqlx::query(
        r#"select id, person_id, guest_name, vehicle_id, standby_station_id, function, breathing_apparatus,
                  breathing_minutes, chemical_suit, breathing_device, "from", "to", loss_of_earnings,
                  during_working_hours, allowances, compensation_override, injured, killed, booked_via, booked_at,
                  terminal_id, terminal_editable
           from incidents.report_personnel where report_id = $1 order by id"#,
    )
    .bind(report_id)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .iter()
        .map(|r| {
            let allowances: Value = r.get("allowances");
            let over: Option<Value> = r.get("compensation_override");
            StoredPersonnel {
                id: r.get("id"),
                entry: Personnel {
                    person_id: r.get("person_id"),
                    guest_name: r.get("guest_name"),
                    vehicle_id: r.get("vehicle_id"),
                    standby_station_id: r.get("standby_station_id"),
                    function: r.get("function"),
                    breathing_apparatus: r.get("breathing_apparatus"),
                    breathing_minutes: r.get("breathing_minutes"),
                    chemical_suit: r.get("chemical_suit"),
                    breathing_device: r.get("breathing_device"),
                    from: r.get("from"),
                    to: r.get("to"),
                    loss_of_earnings: r.get("loss_of_earnings"),
                    during_working_hours: r.get("during_working_hours"),
                    allowances: allowances
                        .as_array()
                        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                        .unwrap_or_default(),
                    compensation_override: over.and_then(|o| {
                        Some((o.get("amount")?.as_f64()?, o.get("reason")?.as_str()?.to_string()))
                    }),
                    injured: r.get("injured"),
                    killed: r.get("killed"),
                    booked_at: r.get("booked_at"),
                },
                booked_via: r.get("booked_via"),
                terminal_id: r.get("terminal_id"),
                terminal_editable: r.get("terminal_editable"),
            }
        })
        .collect())
}

/// The editable content of a stored report (Nest `reportToInput`).
pub async fn load_content(conn: &mut PgConnection, report_id: Uuid) -> ApiResult<Content> {
    let r = sqlx::query(
        r#"select end_confirmed, author_person_id, alarmed_at, departed_at, arrived_at, ended_at, returned_at,
                  situation, actions, cause, incident_commander, weather, equipment
           from incidents.report where id = $1"#,
    )
    .bind(report_id)
    .fetch_one(&mut *conn)
    .await?;
    let personnel = load_personnel(&mut *conn, report_id).await?;
    let vehicles = sqlx::query(
        r#"select vehicle_id, alarmed_at, departed_at, returned_at, kilometres
           from incidents.report_vehicle where report_id = $1 order by id"#,
    )
    .bind(report_id)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|v| VehicleEntry {
        vehicle_id: v.get("vehicle_id"),
        alarmed_at: v.get("alarmed_at"),
        departed_at: v.get("departed_at"),
        returned_at: v.get("returned_at"),
        kilometres: v.get("kilometres"),
    })
    .collect();
    let parties = sqlx::query(
        r#"select role, name, street, postal_code, city, phone, license_plate, notes
           from incidents.involved_party where report_id = $1 order by id"#,
    )
    .bind(report_id)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|p| Party {
        role: p.get("role"),
        name: p.get("name"),
        street: p.get("street"),
        postal_code: p.get("postal_code"),
        city: p.get("city"),
        phone: p.get("phone"),
        license_plate: p.get("license_plate"),
        notes: p.get("notes"),
    })
    .collect();
    let agencies = sqlx::query(
        r#"select organization, forces, vehicles, notes from incidents.other_agency where report_id = $1 order by id"#,
    )
    .bind(report_id)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|a| Agency {
        organization: a.get("organization"),
        forces: a.get("forces"),
        vehicles: a.get("vehicles"),
        notes: a.get("notes"),
    })
    .collect();
    Ok(Content {
        version: None,
        bookings_known_at: None,
        end_confirmed: Some(r.get("end_confirmed")),
        author_person_id: r.get("author_person_id"),
        times: Times {
            alarmed_at: r.get("alarmed_at"),
            departed_at: r.get("departed_at"),
            arrived_at: r.get("arrived_at"),
            ended_at: r.get("ended_at"),
            returned_at: r.get("returned_at"),
        },
        situation: r.get("situation"),
        actions: r.get("actions"),
        cause: r.get("cause"),
        incident_commander: r.get("incident_commander"),
        weather: r.get("weather"),
        equipment: r.get("equipment"),
        personnel: personnel.into_iter().map(|p| p.entry).collect(),
        vehicles,
        parties,
        agencies,
    })
}

// ----- saving -----

/// Normalized text for comparing guests and dispatch numbers: lowercase, without spaces.
pub fn normalized(value: &str) -> String {
    value.to_lowercase().split_whitespace().collect()
}

/// A personnel entry by person, guests by name.
fn entry_key(p: &Personnel) -> String {
    match &p.person_id {
        Some(id) => format!("p:{id}"),
        None => format!("g:{}", normalized(&p.guest_name)),
    }
}

/// Does the entry sent by the client say the same as the stored one (as far as `applyContent` stores it)?
fn same_entry(input: &Personnel, stored: &Personnel) -> bool {
    let breathing = input.breathing_apparatus;
    input.vehicle_id == stored.vehicle_id
        && input.standby_station_id == stored.standby_station_id
        && input.function == stored.function
        && breathing == stored.breathing_apparatus
        && (if breathing { input.breathing_minutes } else { None }) == stored.breathing_minutes
        && (breathing && input.chemical_suit) == stored.chemical_suit
        && (if breathing { input.breathing_device.clone() } else { None }) == stored.breathing_device
        && input.from == stored.from
        && input.to == stored.to
        && input.loss_of_earnings == stored.loss_of_earnings
        && input.during_working_hours == stored.during_working_hours
        && input.allowances == stored.allowances
        && input.compensation_override == stored.compensation_override
        && input.injured == stored.injured
        && input.killed == stored.killed
}

struct Origin {
    booked_via: String,
    booked_at: Option<DateTime<Utc>>,
    terminal_id: Option<String>,
}

struct Merged {
    /// Indexes of the stored entries that stay as they are.
    preserve: HashSet<usize>,
    origins: HashMap<String, Origin>,
    personnel: Vec<Personnel>,
}

/// Bookings of an info terminal change the personnel without changing the version of the report, so the editor of
/// the author may not know them (Nest `mergeBookings`).
fn merge_bookings(stored: &[StoredPersonnel], input: &Content) -> Merged {
    let known_at = input.bookings_known_at.map(|known| known.map(|k| k.timestamp_millis()).unwrap_or(0));
    let stored_persons: HashSet<&String> = stored.iter().filter_map(|p| p.entry.person_id.as_ref()).collect();
    let sent: HashMap<&String, &Personnel> = input
        .personnel
        .iter()
        .filter_map(|p| p.person_id.as_ref().map(|id| (id, p)))
        .collect();
    let mut preserve = HashSet::new();
    let mut origins = HashMap::new();
    for (index, entry) in stored.iter().enumerate() {
        let (Some(person_id), Some(booked_via)) = (&entry.entry.person_id, &entry.booked_via) else { continue };
        let origin = Origin {
            booked_via: booked_via.clone(),
            booked_at: entry.entry.booked_at,
            terminal_id: entry.terminal_id.clone(),
        };
        let own = sent.get(person_id).copied();
        if !entry.terminal_editable {
            origins.insert(person_id.clone(), origin);
            continue;
        }
        let booked_ms = entry.entry.booked_at.map(|b| b.timestamp_millis()).unwrap_or(0);
        let unknown = known_at.is_some_and(|k| booked_ms > k);
        let unchanged = own.is_some_and(|o| {
            o.booked_at.is_some() && o.booked_at == entry.entry.booked_at && same_entry(o, &entry.entry)
        });
        if unknown || unchanged {
            preserve.insert(index);
        } else if own.is_some() {
            origins.insert(person_id.clone(), origin);
        }
    }
    let kept: HashSet<&String> = preserve.iter().filter_map(|i| stored[*i].entry.person_id.as_ref()).collect();
    let personnel = input
        .personnel
        .iter()
        .filter(|p| match &p.person_id {
            None => true,
            Some(id) => !kept.contains(id) && !(p.booked_at.is_some() && !stored_persons.contains(id)),
        })
        .cloned()
        .collect();
    Merged { preserve, origins, personnel }
}

/// Who may not see injuries saves the personnel without them: stored values stay (by person, guests by name), new
/// entries get none.
fn keep_injuries(stored: &[StoredPersonnel], input: &mut Content) {
    let by_key: HashMap<String, &Personnel> = stored.iter().map(|p| (entry_key(&p.entry), &p.entry)).collect();
    for p in &mut input.personnel {
        let before = by_key.get(&entry_key(p));
        p.injured = before.map(|b| b.injured).unwrap_or(false);
        p.killed = before.map(|b| b.killed).unwrap_or(false);
    }
}

/// Validates references to masterdata (department, persons, vehicles) and the personnel of the report.
async fn validate_references(
    conn: &mut PgConnection,
    report: &ReportRow,
    input: &Content,
    personnel: &[Personnel],
) -> ApiResult<()> {
    let person_ids: Vec<String> = personnel.iter().filter_map(|p| p.person_id.clone()).collect();
    if !person_ids.is_empty() {
        let known: Vec<String> = sqlx::query_scalar("select id::text from masterdata.person where id::text = any($1)")
            .bind(&person_ids)
            .fetch_all(&mut *conn)
            .await?;
        if person_ids.iter().any(|id| !known.contains(id)) {
            return Err(bad("incidents.unknownPerson", json!({})));
        }
    }
    let vehicle_ids: Vec<String> = input
        .vehicles
        .iter()
        .map(|v| v.vehicle_id.clone())
        .chain(personnel.iter().filter_map(|p| p.vehicle_id.clone()))
        .collect();
    if !vehicle_ids.is_empty() {
        let known: Vec<String> = sqlx::query_scalar("select id::text from masterdata.vehicle where id::text = any($1)")
            .bind(&vehicle_ids)
            .fetch_all(&mut *conn)
            .await?;
        if vehicle_ids.iter().any(|id| !known.contains(id)) {
            return Err(bad("incidents.unknownVehicle", json!({})));
        }
    }
    if person_ids.iter().collect::<HashSet<_>>().len() != person_ids.len() {
        return Err(bad("incidents.personTwiceInReport", json!({})));
    }
    match &report.department_id {
        Some(department) => {
            let exists: bool = sqlx::query_scalar("select exists(select 1 from masterdata.department where id::text = $1)")
                .bind(department)
                .fetch_one(&mut *conn)
                .await?;
            if !exists {
                return Err(bad("masterdata.unknownDepartment", json!({})));
            }
        }
        None => {
            if get_unit(report.unit.as_deref()).is_none() {
                return Err(bad("incidents.unknownUnit", json!({})));
            }
        }
    }
    Ok(())
}

/// Keeps the content for undo. The state before the first save is kept as well (e.g. after an import). Saves of the
/// same user within ten minutes update the latest revision (auto-save).
async fn record_revision(
    conn: &mut PgConnection,
    report: &ReportRow,
    content: &Content,
    user: &AuthedUser,
) -> ApiResult<()> {
    let now = Utc::now();
    let latest = sqlx::query(
        r#"select id, user_id, saved_at from incidents.report_revision where report_id = $1
           order by saved_at desc limit 1"#,
    )
    .bind(report.id)
    .fetch_optional(&mut *conn)
    .await?;
    if latest.is_none() {
        let before = load_content(&mut *conn, report.id).await?;
        sqlx::query(
            r#"insert into incidents.report_revision (id, report_id, content, user_id, user_name, saved_at)
               values ($1, $2, $3, null, '', $4)"#,
        )
        .bind(Uuid::now_v7())
        .bind(report.id)
        .bind(before.to_json())
        .bind(now - Duration::milliseconds(1))
        .execute(&mut *conn)
        .await?;
    }
    // Keep the most recent revisions only.
    let old: Vec<Uuid> = sqlx::query_scalar(
        r#"select id from incidents.report_revision where report_id = $1 order by saved_at desc offset $2"#,
    )
    .bind(report.id)
    .bind(MAX_REVISIONS - 1)
    .fetch_all(&mut *conn)
    .await?;
    if !old.is_empty() {
        sqlx::query("delete from incidents.report_revision where id = any($1)")
            .bind(&old)
            .execute(&mut *conn)
            .await?;
    }
    let same_user_recent = latest.as_ref().is_some_and(|l| {
        let saved: DateTime<Utc> = l.get("saved_at");
        let by: Option<String> = l.get("user_id");
        by.as_deref() == Some(user.id.to_string().as_str()) && now - saved < Duration::minutes(REVISION_WINDOW_MINUTES)
    });
    if same_user_recent {
        let id: Uuid = latest.as_ref().map(|l| l.get::<Uuid, _>("id")).unwrap_or_default();
        sqlx::query("update incidents.report_revision set content = $2, saved_at = $3 where id = $1")
            .bind(id)
            .bind(content.to_json())
            .bind(now)
            .execute(&mut *conn)
            .await?;
    } else {
        sqlx::query(
            r#"insert into incidents.report_revision (id, report_id, content, user_id, user_name, saved_at)
               values ($1, $2, $3, $4, $5, $6)"#,
        )
        .bind(Uuid::now_v7())
        .bind(report.id)
        .bind(content.to_json())
        .bind(user.id.to_string())
        .bind(&user.display_name)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn insert_personnel(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    report_id: Uuid,
    p: &Personnel,
    origin: Option<&Origin>,
) -> ApiResult<()> {
    let id = Uuid::now_v7();
    let guest = if p.person_id.is_some() { String::new() } else { p.guest_name.trim().to_string() };
    sqlx::query(
        r#"insert into incidents.report_personnel
           (id, report_id, person_id, guest_name, vehicle_id, standby_station_id, function, breathing_apparatus,
            breathing_minutes, chemical_suit, breathing_device, "from", "to", loss_of_earnings, during_working_hours,
            allowances, compensation_override, injured, killed, booked_via, booked_at, terminal_id, terminal_editable)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, false)"#,
    )
    .bind(id)
    .bind(report_id)
    .bind(&p.person_id)
    .bind(guest)
    .bind(&p.vehicle_id)
    .bind(&p.standby_station_id)
    .bind(&p.function)
    .bind(p.breathing_apparatus)
    .bind(if p.breathing_apparatus { p.breathing_minutes } else { None })
    .bind(p.breathing_apparatus && p.chemical_suit)
    .bind(if p.breathing_apparatus { p.breathing_device.clone() } else { None })
    .bind(p.from)
    .bind(p.to)
    .bind(p.loss_of_earnings)
    .bind(p.during_working_hours)
    .bind(json!(p.allowances))
    .bind(p.compensation_override.as_ref().map(|(amount, reason)| json!({ "amount": amount, "reason": reason })))
    .bind(p.injured)
    .bind(p.killed)
    .bind(origin.map(|o| o.booked_via.clone()))
    .bind(origin.and_then(|o| o.booked_at))
    .bind(origin.and_then(|o| o.terminal_id.clone()))
    .execute(&mut *conn)
    .await?;
    history::record_created(conn, actor, PERSONNEL, id, Some(HistoryParent::new(REPORT, report_id)), CHILD_RENAMES).await
}

pub async fn insert_vehicle(conn: &mut PgConnection, actor: &HistoryActor, report_id: Uuid, v: &VehicleEntry) -> ApiResult<()> {
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into incidents.report_vehicle (id, report_id, vehicle_id, alarmed_at, departed_at, returned_at, kilometres)
           values ($1, $2, $3, $4, $5, $6, $7)"#,
    )
    .bind(id)
    .bind(report_id)
    .bind(&v.vehicle_id)
    .bind(v.alarmed_at)
    .bind(v.departed_at)
    .bind(v.returned_at)
    .bind(v.kilometres)
    .execute(&mut *conn)
    .await?;
    history::record_created(conn, actor, VEHICLE, id, Some(HistoryParent::new(REPORT, report_id)), CHILD_RENAMES).await
}

/// Deletes the rows of a child table of the report, one history entry each.
pub async fn delete_children(conn: &mut PgConnection, actor: &HistoryActor, table: &str, report_id: Uuid) -> ApiResult<()> {
    debug_assert!(table.starts_with("incidents."));
    let ids: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select id from {table} where report_id = $1")))
        .bind(report_id)
        .fetch_all(&mut *conn)
        .await?;
    for id in ids {
        history::record_deleted(conn, actor, table, id, Some(HistoryParent::new(REPORT, report_id))).await?;
        sqlx::query(sqlx::AssertSqlSafe(format!("delete from {table} where id = $1"))).bind(id).execute(&mut *conn).await?;
    }
    Ok(())
}

/// Validates and applies the content; releasers lock the report by editing it. Bookings of an info terminal the client
/// did not know yet stay (see `merge_bookings`). Needs the report locked `for update` in the transaction.
pub async fn save_report(
    conn: &mut PgConnection,
    auth: &AuthState,
    user: &AuthedUser,
    report: &ReportRow,
    mut input: Content,
) -> ApiResult<()> {
    assert_version(report.version, input.version)?;
    let actor = crate::access::actor(user);
    let stored = load_personnel(&mut *conn, report.id).await?;
    if !can_see_injuries(user, report) {
        keep_injuries(&stored, &mut input);
    }
    assert_not_led(&auth.db.pool, report).await?;
    let merged = merge_bookings(&stored, &input);
    let mut all: Vec<Personnel> = stored
        .iter()
        .enumerate()
        .filter(|(i, _)| merged.preserve.contains(i))
        .map(|(_, p)| p.entry.clone())
        .collect();
    all.extend(merged.personnel.iter().cloned());
    validate_references(&mut *conn, report, &input, &all).await?;
    let mut revision = input.clone();
    revision.personnel = all.clone();
    record_revision(&mut *conn, report, &revision, user).await?;

    // Other systems sending their own times leave the flag out: their end counts as confirmed.
    let end_confirmed = input.end_confirmed.unwrap_or(true);
    let lock = is_brigade(user, RELEASE);
    let before = history::load_fields(&mut *conn, REPORT, report.id, REPORT_RENAMES, &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update incidents.report set author_person_id = $2, alarmed_at = $3, departed_at = $4, arrived_at = $5,
               ended_at = $6, returned_at = $7, situation = $8, actions = $9, cause = $10, incident_commander = $11,
               weather = $12, equipment = $13, end_confirmed = $14, managed_by = null,
               locked = locked or $15, locked_by = case when $15 then $16 else locked_by end,
               locked_at = case when $15 then now() else locked_at end
           where id = $1"#,
    )
    .bind(report.id)
    .bind(&input.author_person_id)
    .bind(input.times.alarmed_at)
    .bind(input.times.departed_at)
    .bind(input.times.arrived_at)
    .bind(input.times.ended_at)
    .bind(input.times.returned_at)
    .bind(&input.situation)
    .bind(&input.actions)
    .bind(&input.cause)
    .bind(&input.incident_commander)
    .bind(&input.weather)
    .bind(&input.equipment)
    .bind(end_confirmed)
    .bind(lock)
    .bind(&user.display_name)
    .execute(&mut *conn)
    .await?;
    if history::record_updated(&mut *conn, &actor, REPORT, report.id, None, &before, REPORT_RENAMES).await? {
        history::bump_version(&mut *conn, REPORT, report.id).await?;
    }

    // Personnel: all but the preserved entries are replaced.
    for (index, entry) in stored.iter().enumerate() {
        if merged.preserve.contains(&index) {
            continue;
        }
        history::record_deleted(&mut *conn, &actor, PERSONNEL, entry.id, Some(HistoryParent::new(REPORT, report.id))).await?;
        sqlx::query("delete from incidents.report_personnel where id = $1")
            .bind(entry.id)
            .execute(&mut *conn)
            .await?;
    }
    for p in &merged.personnel {
        let origin = p.person_id.as_ref().and_then(|id| merged.origins.get(id));
        insert_personnel(&mut *conn, &actor, report.id, p, origin).await?;
    }

    delete_children(&mut *conn, &actor, VEHICLE, report.id).await?;
    let mut listed: HashSet<String> = HashSet::new();
    for v in &input.vehicles {
        listed.insert(v.vehicle_id.clone());
        insert_vehicle(&mut *conn, &actor, report.id, v).await?;
    }
    // Every vehicle with crew belongs to the report's vehicles (times empty = those of the report).
    for p in &all {
        let Some(vehicle_id) = &p.vehicle_id else { continue };
        if !listed.insert(vehicle_id.clone()) {
            continue;
        }
        let v = VehicleEntry { vehicle_id: vehicle_id.clone(), alarmed_at: None, departed_at: None, returned_at: None, kilometres: None };
        insert_vehicle(&mut *conn, &actor, report.id, &v).await?;
    }

    delete_children(&mut *conn, &actor, PARTY, report.id).await?;
    for p in &input.parties {
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into incidents.involved_party (id, report_id, role, name, street, postal_code, city, phone, license_plate, notes)
               values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)"#,
        )
        .bind(id)
        .bind(report.id)
        .bind(&p.role)
        .bind(&p.name)
        .bind(&p.street)
        .bind(&p.postal_code)
        .bind(&p.city)
        .bind(&p.phone)
        .bind(&p.license_plate)
        .bind(&p.notes)
        .execute(&mut *conn)
        .await?;
        history::record_created(&mut *conn, &actor, PARTY, id, Some(HistoryParent::new(REPORT, report.id)), CHILD_RENAMES).await?;
    }
    delete_children(&mut *conn, &actor, AGENCY, report.id).await?;
    for a in &input.agencies {
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into incidents.other_agency (id, report_id, organization, forces, vehicles, notes)
               values ($1, $2, $3, $4, $5, $6)"#,
        )
        .bind(id)
        .bind(report.id)
        .bind(&a.organization)
        .bind(a.forces)
        .bind(a.vehicles)
        .bind(&a.notes)
        .execute(&mut *conn)
        .await?;
        history::record_created(&mut *conn, &actor, AGENCY, id, Some(HistoryParent::new(REPORT, report.id)), CHILD_RENAMES).await?;
    }
    Ok(())
}

pub fn not_found() -> ForgaError {
    ForgaError::not_found()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body() -> Value {
        json!({
            "version": 3,
            "times": { "alarmedAt": "2026-11-24T10:00:00+01:00", "returnedAt": "2026-11-24T10:00:00Z" },
            "personnel": [{ "personId": "0192f2c0-0000-7000-8000-000000000001", "vehicleId": "0192f2c0-0000-7000-8000-000000000002" }],
        })
    }

    #[test]
    fn parses_defaults_and_times() {
        let c = Content::parse(body()).expect("valid");
        assert_eq!(c.version, Some(3));
        assert_eq!(c.times.returned_at - c.times.alarmed_at, Duration::hours(1));
        assert_eq!(c.weather, json!({ "influence": false, "conditions": [] }));
        assert!(!c.personnel[0].breathing_apparatus);
        assert_eq!(c.bookings_known_at, None);
    }

    #[test]
    fn distinguishes_absent_and_null_bookings_known_at() {
        let mut b = body();
        b["bookingsKnownAt"] = Value::Null;
        assert_eq!(Content::parse(b).unwrap().bookings_known_at, Some(None));
    }

    #[test]
    fn rejects_entries_without_person_or_guest_and_vehicle_with_standby() {
        let mut b = body();
        b["personnel"] = json!([{ "guestName": "  " }]);
        assert!(Content::parse(b).is_err());
        let mut b = body();
        b["personnel"][0]["standbyStationId"] = json!("0192f2c0-0000-7000-8000-000000000003");
        assert!(Content::parse(b).is_err());
        let mut b = body();
        b["times"] = Value::Null;
        assert!(Content::parse(b).is_err());
    }

    fn stored(person: &str, via: Option<&str>, editable: bool, booked_at: i64) -> StoredPersonnel {
        let mut entry = Content::parse(body()).unwrap().personnel.remove(0);
        entry.person_id = Some(person.to_string());
        entry.booked_at = DateTime::from_timestamp(booked_at, 0);
        StoredPersonnel {
            id: Uuid::now_v7(),
            entry,
            booked_via: via.map(str::to_string),
            terminal_id: None,
            terminal_editable: editable,
        }
    }

    #[test]
    fn keeps_terminal_bookings_the_client_did_not_know() {
        let stored = vec![stored("a", Some("info-terminal"), true, 2_000)];
        let mut input = Content::parse(body()).unwrap();
        input.personnel[0].person_id = Some("b".into());
        input.bookings_known_at = Some(DateTime::from_timestamp(1_000, 0));
        let merged = merge_bookings(&stored, &input);
        assert!(merged.preserve.contains(&0));
        assert_eq!(merged.personnel.len(), 1);
    }

    #[test]
    fn known_and_changed_entry_belongs_to_the_author_with_origin() {
        let stored = vec![stored("a", Some("info-terminal"), true, 1_000)];
        let mut input = Content::parse(body()).unwrap();
        input.personnel[0].person_id = Some("a".into());
        input.personnel[0].booked_at = DateTime::from_timestamp(1_000, 0);
        input.personnel[0].function = Some("group-leader".into());
        input.bookings_known_at = Some(DateTime::from_timestamp(1_000, 0));
        let merged = merge_bookings(&stored, &input);
        assert!(merged.preserve.is_empty());
        assert!(merged.origins.contains_key("a"));
    }

    #[test]
    fn entry_removed_at_the_terminal_is_not_added_again() {
        let mut input = Content::parse(body()).unwrap();
        input.personnel[0].person_id = Some("gone".into());
        input.personnel[0].booked_at = DateTime::from_timestamp(1_000, 0);
        let merged = merge_bookings(&[], &input);
        assert!(merged.personnel.is_empty());
    }

    #[test]
    fn revision_content_round_trips() {
        let c = Content::parse(body()).unwrap();
        let json = c.to_json();
        assert!(json.get("version").is_none());
        let again = Content::parse(json).unwrap();
        assert_eq!(again.personnel, c.personnel);
    }
}
