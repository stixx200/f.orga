//! Run exports (Nest `RunsController` workbook / statements PDF / SEPA XML / transfer CSV).

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::auth::AuthState;
use forga_core::documents::{self, Block, LetterOptions, StyledSheet};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_permission, require_user};
use forga_core::validate::berlin_today;
use serde::Deserialize;
use serde_json::Value;
use sqlx::{PgConnection, Row};

use crate::runs::{assert_can_read, detail, euro, german_date, normalize_iban, payees, person_name, valid_iban, Detail};
use crate::write::{load_config, ItemRec, RUNS};

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/compensation/runs/{id}/export.xlsx", get(workbook))
        .route("/api/compensation/runs/{id}/statements.pdf", get(statements))
        .route("/api/compensation/runs/{id}/transfer.xml", get(transfer_xml))
        .route("/api/compensation/runs/{id}/transfer.csv", get(transfer_csv))
        .with_state(auth)
}

pub(crate) async fn require_step_up(auth: &AuthState, user: &forga_core::auth::AuthedUser) -> ApiResult<()> {
    if auth.security_settings().await?.mfa_enabled && user.elevated_until.is_none() {
        return Err(
            ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled),
        );
    }
    Ok(())
}

fn problem_text(code: &str, lang: &str) -> String {
    let (de, en) = match code {
        "amount-missing" => ("Betrag fehlt (Verdienstausfall oder kein Satz)", "Amount missing (loss of earnings or no rate)"),
        "time-missing" => ("Zeit fehlt", "Time missing"),
        "working-hours-conflict" => ("Arbeitszeit und Betrag oder Verdienstausfall", "Working hours with amount or loss of earnings"),
        "duplicate" => ("Doppelt (gleicher Beginn)", "Duplicate (same start)"),
        "overlap" => ("Überschneidung", "Overlap"),
        "no-iban" => ("Keine Bankverbindung", "No bank account"),
        "max-holders" => ("Höchstzahl der Inhaber überschritten", "Maximum number of holders exceeded"),
        "negative-total" => (
            "Summe negativ: wird mit dem nächsten Lauf verrechnet",
            "Negative total: offset against the next run",
        ),
        "report-not-released" => (
            "Einsatzbericht des Zeitraums nicht freigegeben",
            "Incident report of the period not released",
        ),
        "refreshment" => (
            "Erfrischungszuschuss (ohne Betrag in der Satzung)",
            "Refreshment allowance (no amount in the statute)",
        ),
        "multi-day" => (
            "Mehrtägiger Einsatz: Einzelabrechnung in tatsächlicher Höhe",
            "Multi-day incident: settle actual amounts individually",
        ),
        "above-day-maximum" => ("Höchstbetrag je Tag überschritten", "Maximum per day exceeded"),
        "other-payment" => (
            "Andere Zahlungsart (beim Abschluss bestätigt, keine Bankverbindung)",
            "Other payment method (confirmed when closing, no bank account)",
        ),
        other => return other.to_string(),
    };
    if lang == "en" { en } else { de }.to_string()
}

fn source_text(source: &str, lang: &str) -> String {
    let (de, en) = match source {
        "incident" => ("Einsatz", "Incident"),
        "training" => ("Dienst", "Session"),
        "function" => ("Funktionspauschale", "Function allowance"),
        "manual" => ("von Hand", "Manual"),
        "duty" => ("EvD-Dienst", "Duty officer service"),
        "course" => ("Lehrgang", "Course"),
        other => return other.to_string(),
    };
    if lang == "en" { en } else { de }.to_string()
}

fn kind_text(kind: &str, de: bool) -> String {
    match kind {
        "compensation" => if de { "Entschädigung" } else { "Compensation" },
        "loss-of-earnings" => if de { "Verdienstausfall" } else { "Loss of earnings" },
        "flat-rate" => if de { "Pauschale" } else { "Flat rate" },
        "expenses" => if de { "Auslagen" } else { "Expenses" },
        other => return other.to_string(),
    }
    .to_string()
}

fn format_date(value: &str, lang: &str) -> String {
    if lang == "en" {
        value.to_string()
    } else {
        german_date(value)
    }
}

fn format_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn format_cell_opt(value: Option<f64>) -> String {
    value.map(format_number).unwrap_or_default()
}

fn format_time(at: Option<DateTime<Utc>>, de: bool) -> String {
    let Some(at) = at else { return String::new() };
    let local = at.with_timezone(&Berlin);
    if de {
        local.format("%d.%m.%y, %H:%M").to_string()
    } else {
        local.format("%d/%m/%Y, %H:%M").to_string()
    }
}

async fn department_names(conn: &mut PgConnection) -> ApiResult<HashMap<String, String>> {
    let rows = sqlx::query("select id::text as id, name from masterdata.department")
        .fetch_all(&mut *conn)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get::<String, _>("id"), r.get::<String, _>("name")))
        .collect())
}

async fn brigade_name(conn: &mut PgConnection) -> ApiResult<String> {
    let value: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'brigade'")
        .fetch_optional(conn)
        .await?;
    Ok(value
        .as_ref()
        .and_then(|v| v.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string())
}

#[derive(Debug, Deserialize)]
struct LangQuery {
    lang: Option<String>,
}

async fn workbook(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<LangQuery>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    assert_can_read(&user)?;
    let lang = if q.lang.as_deref() == Some("en") { "en" } else { "de" };
    let de = lang == "de";
    let mut conn = auth.db.pool.acquire().await?;
    let d = detail(&mut conn, &id).await?;
    let departments = department_names(&mut conn).await?;
    let brigade = brigade_name(&mut conn).await?;
    let dep = |department_id: Option<&str>| -> String {
        match department_id {
            Some(id) => departments.get(id).cloned().unwrap_or_default(),
            None => if de { "(ohne)" } else { "(none)" }.to_string(),
        }
    };
    let subtitle = format!(
        "{} · {} {} · {} – {}",
        brigade,
        if de { "Lauf" } else { "Run" },
        d.run.number,
        format_date(&d.run.from, lang),
        format_date(&d.run.to, lang)
    );
    let total_label = if de { "GESAMT" } else { "TOTAL" };

    let mut person_rows: Vec<Vec<String>> = d
        .persons
        .iter()
        .map(|p| {
            vec![
                dep(p.department_id.as_deref()),
                p.name.clone(),
                format_number(p.reports.len() as f64),
                format_number(p.trainings.len() as f64),
                format_number(p.amount),
            ]
        })
        .collect();
    person_rows.push(vec![
        total_label.to_string(),
        String::new(),
        String::new(),
        String::new(),
        format_number(d.total),
    ]);

    let mut dept_rows: Vec<Vec<String>> = d
        .departments
        .iter()
        .map(|row| {
            let department_id = row.get("departmentId").and_then(Value::as_str);
            vec![
                dep(department_id),
                format_number(row.get("persons").and_then(Value::as_u64).unwrap_or(0) as f64),
                format_number(row.get("incidents").and_then(Value::as_u64).unwrap_or(0) as f64),
                format_number(row.get("amount").and_then(Value::as_f64).unwrap_or(0.0)),
            ]
        })
        .collect();
    dept_rows.push(vec![
        total_label.to_string(),
        String::new(),
        String::new(),
        format_number(d.total),
    ]);

    let item_rows: Vec<Vec<String>> = d
        .items
        .iter()
        .map(|i| {
            let note = [
                if i.working_hours { "(AZ)" } else { "" },
                if i.correction {
                    if de { "Korrektur" } else { "Correction" }
                } else {
                    ""
                },
                i.reason.as_str(),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
            vec![
                dep(i.department_id.as_deref()),
                person_name(d.people.get(&i.person_id)),
                if i.from.is_some() {
                    format_time(i.from, de)
                } else {
                    format_date(&i.date, lang)
                },
                format_time(i.to, de),
                source_text(&i.source, lang),
                i.label.clone(),
                kind_text(&i.kind, de),
                format_cell_opt(i.hours),
                format_cell_opt(i.rate),
                format_cell_opt(i.amount),
                note,
            ]
        })
        .collect();

    let problem_rows: Vec<Vec<String>> = d
        .problems
        .iter()
        .map(|p| vec![problem_text(p.code, lang), p.name.clone(), p.detail.clone()])
        .collect();

    let mut lost: Vec<Vec<String>> = d
        .items
        .iter()
        .filter(|i| i.kind == "loss-of-earnings")
        .map(|i| {
            let person = d.people.get(&i.person_id);
            vec![
                person
                    .map(|p| p.employer_name.clone())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| "–".to_string()),
                person_name(person),
                format_date(&i.date, lang),
                i.label.clone(),
                format_cell_opt(i.amount),
            ]
        })
        .collect();
    lost.sort_by(|a, b| a[0].to_lowercase().cmp(&b[0].to_lowercase()));

    let sheets = [
        StyledSheet {
            name: if de { "Betrag pro Person" } else { "Amount per person" }.into(),
            title: if de { "Betrag pro Person" } else { "Amount per person" }.into(),
            subtitle: subtitle.clone(),
            headers: if de {
                vec!["Abteilung", "Name", "Einsätze", "Dienste", "Betrag (€)"]
            } else {
                vec!["Department", "Name", "Incidents", "Sessions", "Amount (€)"]
            }
            .into_iter()
            .map(str::to_string)
            .collect(),
            rows: person_rows,
            widths: vec![24.0, 30.0, 12.0, 12.0, 14.0],
            purpose: None,
            footer: None, numeric: Vec::new() },
        StyledSheet {
            name: if de { "Summe je Abteilung" } else { "Total per department" }.into(),
            title: if de { "Summe je Abteilung" } else { "Total per department" }.into(),
            subtitle: subtitle.clone(),
            headers: if de {
                vec!["Abteilung", "Personen", "Einsätze", "Betrag (€)"]
            } else {
                vec!["Department", "Persons", "Incidents", "Amount (€)"]
            }
            .into_iter()
            .map(str::to_string)
            .collect(),
            rows: dept_rows,
            widths: vec![28.0, 12.0, 12.0, 14.0],
            purpose: None,
            footer: None, numeric: Vec::new() },
        StyledSheet {
            name: if de { "Posten" } else { "Items" }.into(),
            title: if de { "Posten" } else { "Items" }.into(),
            subtitle: subtitle.clone(),
            headers: if de {
                vec![
                    "Abteilung", "Name", "Beginn", "Ende", "Quelle", "Bezeichnung", "Art", "Stunden", "Satz (€)",
                    "Betrag (€)", "Hinweis",
                ]
            } else {
                vec![
                    "Department", "Name", "Begin", "End", "Source", "Label", "Kind", "Hours", "Rate (€)",
                    "Amount (€)", "Note",
                ]
            }
            .into_iter()
            .map(str::to_string)
            .collect(),
            rows: item_rows,
            widths: vec![22.0, 28.0, 18.0, 18.0, 10.0, 30.0, 16.0, 10.0, 10.0, 12.0, 30.0],
            purpose: None,
            footer: None, numeric: Vec::new() },
        StyledSheet {
            name: if de { "Hinweise" } else { "Notes" }.into(),
            title: if de { "Hinweise" } else { "Notes" }.into(),
            subtitle: subtitle.clone(),
            headers: if de {
                vec!["Hinweis", "Name", "Bezeichnung"]
            } else {
                vec!["Note", "Name", "Label"]
            }
            .into_iter()
            .map(str::to_string)
            .collect(),
            rows: problem_rows,
            widths: vec![40.0, 30.0, 50.0],
            purpose: None,
            footer: None, numeric: Vec::new() },
        StyledSheet {
            name: if de { "Verdienstausfall" } else { "Loss of earnings" }.into(),
            title: if de {
                "Verdienstausfall je Arbeitgeber"
            } else {
                "Loss of earnings per employer"
            }
            .into(),
            subtitle,
            headers: if de {
                vec!["Arbeitgeber", "Person", "Datum", "Bezeichnung", "Betrag (€)"]
            } else {
                vec!["Employer", "Person", "Date", "Label", "Amount (€)"]
            }
            .into_iter()
            .map(str::to_string)
            .collect(),
            rows: lost,
            widths: vec![30.0, 28.0, 14.0, 30.0, 14.0],
            purpose: None,
            footer: None, numeric: Vec::new() },
    ];

    let bytes = documents::render_styled_workbook(&sheets).map_err(|_| {
        ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "compensation.exportFailed")
    })?;
    Ok(documents::file_response(
        bytes,
        documents::XLSX_CONTENT_TYPE,
        &format!("Entschaedigung_{}.xlsx", d.run.number),
        false,
    ))
}

#[derive(Debug, Deserialize)]
struct StatementsQuery {
    #[serde(rename = "departmentId")]
    department_id: Option<String>,
}

async fn statements(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<StatementsQuery>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    assert_can_read(&user)?;
    require_step_up(&auth, &user).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let d = detail(&mut conn, &id).await?;
    let department_id = q.department_id.filter(|s| !s.is_empty());
    let persons: Vec<_> = d
        .persons
        .iter()
        .filter(|p| department_id.as_ref().map_or(true, |dep| p.department_id.as_ref() == Some(dep)))
        .collect();
    if persons.is_empty() {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "compensation.noStatements"));
    }
    let departments = department_names(&mut conn).await?;
    let brigade = brigade_name(&mut conn).await?;
    let other_payment: HashSet<String> = d
        .run
        .manual_payouts
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|p| p.get("personIds").and_then(Value::as_array).cloned().unwrap_or_default())
        .filter_map(|id| id.as_str().map(str::to_string))
        .collect();

    let mut blocks = Vec::new();
    for (index, person) in persons.iter().enumerate() {
        if index > 0 {
            blocks.push(Block::Spacer(24.0));
        }
        let details = d.people.get(&person.person_id);
        let address_lines: Vec<String> = [
            details
                .map(|p| format!("{} {}", p.first_name, p.last_name).trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| person.name.clone()),
            details.map(|p| p.street.clone()).unwrap_or_default(),
            details
                .map(|p| format!("{} {}", p.postal_code, p.city).trim().to_string())
                .unwrap_or_default(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
        blocks.push(Block::Lines(address_lines));
        blocks.push(Block::Title(format!("Abrechnung der Entschädigung {}", d.run.number)));
        let mut period = format!(
            "Zeitraum {} bis {}",
            german_date(&d.run.from),
            german_date(&d.run.to)
        );
        if let Some(dep) = person.department_id.as_ref().and_then(|id| departments.get(id)) {
            period.push_str(" · ");
            period.push_str(dep);
        }
        blocks.push(Block::Paragraph(period));

        let items: Vec<&ItemRec> = d.items.iter().filter(|i| i.person_id == person.person_id).collect();
        let rows: Vec<Vec<String>> = items
            .iter()
            .map(|i| {
                let mut label = i.label.clone();
                let kind = match i.kind.as_str() {
                    "loss-of-earnings" => Some("Verdienstausfall"),
                    "expenses" => Some("Auslagen"),
                    _ => None,
                };
                if let Some(kind) = kind {
                    if !label.contains(kind) {
                        label.push_str(" – ");
                        label.push_str(kind);
                    }
                }
                if i.working_hours {
                    label.push_str(" (AZ)");
                }
                if i.correction {
                    label.push_str(" (Korrektur)");
                }
                vec![
                    german_date(&i.date),
                    label,
                    i.hours.map(|h| format_number(h).replace('.', ",")).unwrap_or_default(),
                    i.rate.map(euro).unwrap_or_default(),
                    i.amount.map(euro).unwrap_or_else(|| "offen".to_string()),
                ]
            })
            .collect();
        let mut table_rows = rows;
        table_rows.push(vec![
            "Summe".into(),
            String::new(),
            String::new(),
            String::new(),
            euro(person.amount),
        ]);
        blocks.push(Block::Table {
            headers: vec!["Datum".into(), "Bezeichnung".into(), "Std.".into(), "Satz".into(), "Betrag".into()],
            rows: table_rows,
        });

        let iban = details
            .map(|p| p.iban.replace(char::is_whitespace, ""))
            .filter(|s| !s.is_empty())
            .map(|s| format!("…{}", &s[s.len().saturating_sub(4)..]))
            .unwrap_or_default();
        let payout_text = if person.amount <= 0.0 {
            "Es ergibt sich keine Auszahlung.".to_string()
        } else if other_payment.contains(&person.person_id) {
            "Ohne Bankverbindung wird der Betrag auf anderem Weg ausgezahlt.".to_string()
        } else if !iban.is_empty() {
            format!("Der Betrag wird auf das Konto {iban} überwiesen.")
        } else {
            "Für die Überweisung fehlt eine Bankverbindung.".to_string()
        };
        blocks.push(Block::Paragraph(payout_text));

        if let Some(from) = details.and_then(|p| p.assigned_from.as_deref()) {
            if items.iter().any(|i| i.kind == "loss-of-earnings" && i.date.as_str() >= from) {
                let employer = details
                    .map(|p| p.employer_name.clone())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| "den Arbeitgeber".to_string());
                blocks.push(Block::Paragraph(format!(
                    "Der Verdienstausfall ist an {employer} abgetreten und wird dorthin überwiesen."
                )));
            }
        }
    }

    let pdf = documents::render_letter_pdf(&LetterOptions {
        title: format!("Abrechnung {}", d.run.number),
        brigade,
        language: "de".into(),
        date_label: german_date(&berlin_today()),
        blocks,
        attachments: vec![],
    });
    Ok(documents::file_response(
        pdf,
        documents::PDF_CONTENT_TYPE,
        &format!("Abrechnungen_{}.pdf", d.run.number),
        true,
    ))
}

struct TransferPayee {
    key: String,
    name: String,
    iban: String,
    amount: f64,
    purpose: String,
}

fn without_iban_names(detail: &Detail) -> HashSet<String> {
    detail
        .run
        .without_iban
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

pub(crate) fn confirmed_person_ids(detail: &Detail) -> HashSet<String> {
    detail
        .run
        .manual_payouts
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|p| p.get("personIds").and_then(Value::as_array).cloned().unwrap_or_default())
        .filter_map(|id| id.as_str().map(str::to_string))
        .collect()
}

/// A run whose payout files may be created: closed, and factually approved if the settings require it.
pub(crate) async fn payable_detail(conn: &mut PgConnection, id: &str) -> ApiResult<Detail> {
    let detail = detail(conn, id).await?;
    if detail.run.status == "draft" {
        return Err(ForgaError::conflict("compensation.runNotClosed"));
    }
    let config = load_config(conn).await?;
    if config.factual_approval && detail.run.approved_at.is_none() {
        return Err(ForgaError::conflict("compensation.approvalMissing"));
    }
    Ok(detail)
}

/// Payees of the SEPA files: persons with a bank account and employers; persons paid to a business partner account
/// are left out (see `payout_export`).
async fn transfers(conn: &mut PgConnection, id: &str, purpose_template: &str) -> ApiResult<(Detail, Vec<TransferPayee>)> {
    let detail = payable_detail(conn, id).await?;
    let purpose = purpose_template.replace(
        "{period}",
        &format!("{}–{}", german_date(&detail.run.from), german_date(&detail.run.to)),
    );
    let confirmed = confirmed_person_ids(&detail);
    let without = without_iban_names(&detail);
    let payees: Vec<TransferPayee> = payees(&detail)
        .into_iter()
        .map(|p| {
            let purpose = if p.key.starts_with("employer-") {
                format!("{purpose} – Verdienstausfall")
            } else {
                purpose.clone()
            };
            (p, purpose)
        })
        .filter(|(p, _)| {
            !p.partner
                && !p.person_ids.iter().any(|id| confirmed.contains(id))
                && (valid_iban(&p.iban) || !without.contains(&p.name))
        })
        .map(|(p, purpose)| TransferPayee {
            key: p.key,
            name: p.name,
            iban: p.iban,
            amount: p.amount,
            purpose,
        })
        .collect();
    let invalid: Vec<String> = payees
        .iter()
        .filter(|p| !valid_iban(&p.iban))
        .map(|p| p.name.clone())
        .collect();
    if !invalid.is_empty() {
        return Err(ForgaError::conflict("compensation.invalidIban").with_params(serde_json::json!({
            "names": invalid.join(", "),
        })));
    }
    Ok((detail, payees))
}

/// Number of persons paid to a business partner account: not part of the SEPA files.
fn partner_count(detail: &Detail) -> usize {
    payees(detail).iter().filter(|p| p.partner).count()
}

/// `X-Forga-Left-Out`: how many persons the file leaves out (the UI tells the user).
pub(crate) fn with_left_out(mut response: Response, count: usize) -> Response {
    if let Ok(value) = axum::http::HeaderValue::from_str(&count.to_string()) {
        response.headers_mut().insert("x-forga-left-out", value);
    }
    response
}

fn escape_csv(value: &str) -> String {
    let text = if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{value}")
    } else {
        value.to_string()
    };
    if text.contains([';', '"', '\n']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

fn sepa_text(text: &str, max: usize) -> String {
    let replaced = text
        .replace('Ä', "Ae")
        .replace('Ö', "Oe")
        .replace('Ü', "Ue")
        .replace('ä', "ae")
        .replace('ö', "oe")
        .replace('ü', "ue")
        .replace('ß', "ss");
    let cleaned: String = replaced
        .chars()
        .map(|c| {
            if matches!(c, 'A'..='Z' | 'a'..='z' | '0'..='9' | ' ' | '/' | '-' | '?' | ':' | '(' | ')' | '.' | ',' | '\'' | '+')
            {
                c
            } else {
                ' '
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max).collect()
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn to_base36(mut n: u128) -> String {
    if n == 0 {
        return "0".into();
    }
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_else(|_| "0".into())
}

fn sepa_credit_transfer(
    payer: &crate::write::Payer,
    transfers: &[(String, String, String, f64, String)],
    message_id: &str,
    execution_date: &str,
    created_at: DateTime<Utc>,
) -> String {
    let total = transfers.iter().map(|t| (t.3 * 100.0).round() as i64).sum::<i64>() as f64 / 100.0;
    let id = sepa_text(message_id, 35);
    let created = created_at.to_rfc3339_opts(SecondsFormat::Secs, true);
    let created = created.get(..19).unwrap_or(&created);
    let mut lines = vec![
        r#"<?xml version="1.0" encoding="UTF-8"?>"#.to_string(),
        r#"<Document xmlns="urn:iso:std:iso:20022:tech:xsd:pain.001.001.09">"#.into(),
        "<CstmrCdtTrfInitn>".into(),
        "<GrpHdr>".into(),
        format!("<MsgId>{}</MsgId>", xml_escape(&id)),
        format!("<CreDtTm>{created}</CreDtTm>"),
        format!("<NbOfTxs>{}</NbOfTxs>", transfers.len()),
        format!("<CtrlSum>{:.2}</CtrlSum>", total),
        format!(
            "<InitgPty><Nm>{}</Nm></InitgPty>",
            xml_escape(&sepa_text(&payer.name, 70))
        ),
        "</GrpHdr>".into(),
        "<PmtInf>".into(),
        format!("<PmtInfId>{}</PmtInfId>", xml_escape(&id)),
        "<PmtMtd>TRF</PmtMtd>".into(),
        format!("<NbOfTxs>{}</NbOfTxs>", transfers.len()),
        format!("<CtrlSum>{:.2}</CtrlSum>", total),
        "<PmtTpInf><SvcLvl><Cd>SEPA</Cd></SvcLvl></PmtTpInf>".into(),
        format!("<ReqdExctnDt><Dt>{execution_date}</Dt></ReqdExctnDt>"),
        format!("<Dbtr><Nm>{}</Nm></Dbtr>", xml_escape(&sepa_text(&payer.name, 70))),
        format!(
            "<DbtrAcct><Id><IBAN>{}</IBAN></Id></DbtrAcct>",
            normalize_iban(&payer.iban)
        ),
    ];
    if payer.bic.trim().is_empty() {
        lines.push(
            "<DbtrAgt><FinInstnId><Othr><Id>NOTPROVIDED</Id></Othr></FinInstnId></DbtrAgt>".into(),
        );
    } else {
        lines.push(format!(
            "<DbtrAgt><FinInstnId><BICFI>{}</BICFI></FinInstnId></DbtrAgt>",
            payer.bic.replace(char::is_whitespace, "").to_uppercase()
        ));
    }
    lines.push("<ChrgBr>SLEV</ChrgBr>".into());
    for (end_to_end, name, iban, amount, purpose) in transfers {
        lines.push("<CdtTrfTxInf>".into());
        lines.push(format!(
            "<PmtId><EndToEndId>{}</EndToEndId></PmtId>",
            xml_escape(&sepa_text(end_to_end, 35))
        ));
        lines.push(format!(
            "<Amt><InstdAmt Ccy=\"EUR\">{:.2}</InstdAmt></Amt>",
            amount
        ));
        lines.push(format!(
            "<Cdtr><Nm>{}</Nm></Cdtr>",
            xml_escape(&sepa_text(name, 70))
        ));
        lines.push(format!(
            "<CdtrAcct><Id><IBAN>{}</IBAN></Id></CdtrAcct>",
            normalize_iban(iban)
        ));
        lines.push(format!(
            "<RmtInf><Ustrd>{}</Ustrd></RmtInf>",
            xml_escape(&sepa_text(purpose, 140))
        ));
        lines.push("</CdtTrfTxInf>".into());
    }
    lines.push("</PmtInf>".into());
    lines.push("</CstmrCdtTrfInitn>".into());
    lines.push("</Document>".into());
    format!("{}\n", lines.join("\n"))
}

#[derive(Debug, Deserialize)]
struct TransferXmlQuery {
    #[serde(rename = "executionDate")]
    execution_date: Option<String>,
}

fn is_iso_date(value: &str) -> bool {
    value.len() == 10
        && value.as_bytes().iter().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                *b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
}

async fn transfer_xml(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TransferXmlQuery>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, RUNS).await?;
    require_step_up(&auth, &user).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let config = load_config(&mut conn).await?;
    if config.payer.name.trim().is_empty() || !valid_iban(&config.payer.iban) {
        return Err(ForgaError::bad_request("compensation.payerMissing"));
    }
    let execution_date = q
        .execution_date
        .as_deref()
        .filter(|d| is_iso_date(d))
        .map(str::to_string)
        .unwrap_or_else(berlin_today);
    let (detail, payees) = transfers(&mut conn, &id, &config.transfer_purpose).await?;
    let now = Utc::now();
    let message_id = format!(
        "FORGA-{}-{}",
        detail.run.number,
        to_base36(now.timestamp_millis() as u128)
    );
    let list: Vec<(String, String, String, f64, String)> = payees
        .into_iter()
        .map(|p| {
            let end = if p.key.len() <= 8 {
                p.key.clone()
            } else {
                p.key[p.key.len() - 8..].to_string()
            };
            (
                format!("{}-{end}", detail.run.number),
                p.name,
                p.iban,
                p.amount,
                p.purpose,
            )
        })
        .collect();
    let xml = sepa_credit_transfer(&config.payer, &list, &message_id, &execution_date, now);
    Ok(with_left_out(
        documents::file_response(
            xml.into_bytes(),
            "application/xml; charset=utf-8",
            &format!("SEPA_{}.xml", detail.run.number),
            false,
        ),
        partner_count(&detail),
    ))
}

async fn transfer_csv(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, RUNS).await?;
    require_step_up(&auth, &user).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let config = load_config(&mut conn).await?;
    let (detail, payees) = transfers(&mut conn, &id, &config.transfer_purpose).await?;
    let lines: Vec<String> = payees
        .into_iter()
        .map(|p| {
            [
                escape_csv(&p.name),
                escape_csv(&p.iban),
                escape_csv(&format!("{:.2}", p.amount).replace('.', ",")),
                escape_csv(&p.purpose),
            ]
            .join(";")
        })
        .collect();
    let mut csv = String::from("\u{FEFF}Name;IBAN;Betrag;Verwendungszweck\r\n");
    for line in lines {
        csv.push_str(&line);
        csv.push_str("\r\n");
    }
    Ok(with_left_out(
        documents::file_response(
            csv.into_bytes(),
            "text/csv; charset=utf-8",
            &format!("Ueberweisungen_{}.csv", detail.run.number),
            false,
        ),
        partner_count(&detail),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sepa_text_normalizes_umlauts() {
        assert_eq!(sepa_text("Müller & Söhne <Grüße>", 70), "Mueller Soehne Gruesse");
        assert_eq!(sepa_text(&"x".repeat(200), 140).len(), 140);
    }
}
