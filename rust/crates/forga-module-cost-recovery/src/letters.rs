//! Notice and payment-reminder PDFs (Nest `renderPdf` / `reminderPdf`) via `forga_core::documents`.

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::auth::AuthState;
use forga_core::documents::{self, Block, LetterOptions, PDF_CONTENT_TYPE};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_permission, require_user};
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::calculation::{paid_of, round2, total_of};
use crate::incident_calc::{clean_location, load_incident};
use crate::settings::{load_config, Config};

const READ: &str = "cost-recovery.read";

fn without_role(name: &str) -> String {
    let trimmed = name.trim_end();
    if trimmed.ends_with(')') {
        if let Some(open) = trimmed.rfind('(') {
            if !trimmed[open + 1..trimmed.len() - 1].contains(')') {
                return trimmed[..open].trim_end().to_string();
            }
        }
    }
    name.to_string()
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/cost-recovery/notices/{id}/pdf", get(notice_pdf))
        .route(
            "/api/cost-recovery/notices/{id}/reminders/{index}/pdf",
            get(reminder_pdf),
        )
        .with_state(auth)
}

fn berlin_date(at: DateTime<Utc>) -> String {
    at.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

fn berlin_today() -> String {
    Utc::now().with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

fn german_date(iso_day: &str) -> String {
    let parts: Vec<&str> = iso_day.split('-').collect();
    if parts.len() == 3 {
        format!("{}.{}.{}", parts[2], parts[1], parts[0])
    } else {
        iso_day.to_string()
    }
}

fn german_number(value: f64) -> String {
    format!("{}", round2(value)).replace('.', ",")
}

fn euro(value: f64) -> String {
    let rounded = round2(value);
    let negative = rounded < 0.0;
    let abs = rounded.abs();
    let int = abs.trunc() as i64;
    let frac = ((abs.fract() * 100.0) + 0.5).floor() as i64;
    let int_s = int
        .to_string()
        .as_bytes()
        .rchunks(3)
        .rev()
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect::<Vec<_>>()
        .join(".");
    format!(
        "{}{int_s},{:02} €",
        if negative { "-" } else { "" },
        frac
    )
}

fn time_berlin(iso: &str) -> String {
    let Ok(dt) = DateTime::parse_from_rfc3339(iso) else {
        return String::new();
    };
    dt.with_timezone(&Berlin).format("%H:%M").to_string()
}

fn address(d: &Value) -> String {
    [
        d.get("name").and_then(Value::as_str).unwrap_or(""),
        d.get("street").and_then(Value::as_str).unwrap_or(""),
        format!(
            "{} {}",
            d.get("postalCode").and_then(Value::as_str).unwrap_or(""),
            d.get("city").and_then(Value::as_str).unwrap_or("")
        )
        .trim(),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join("\n")
}

fn quantity_text(p: &Value) -> String {
    let kind = p.get("kind").and_then(Value::as_str).unwrap_or("");
    let unit = p.get("unit").and_then(Value::as_str).unwrap_or("h");
    let quantity = p.get("quantity").and_then(Value::as_f64).unwrap_or(0.0);
    if kind == "personnel" {
        if let Some(persons) = p.get("persons").and_then(Value::as_i64) {
            if let Some(hours_each) = p.get("hoursEach").and_then(Value::as_f64) {
                return format!("{persons} × {} {unit}", german_number(hours_each));
            }
            return format!("{persons} Pers., {} {unit}", german_number(quantity));
        }
    }
    format!("{} {unit}", german_number(quantity))
}

fn rounding_text(rounding: &str) -> &'static str {
    match rounding {
        "started-half-hour" => "je angefangene halbe Stunde",
        "started-hour" => "je angefangene Stunde",
        _ => "bis 30 Minuten eine halbe Stunde, darüber je angefangene Stunde",
    }
}

async fn brigade_name(pool: &PgPool) -> ApiResult<String> {
    let value: Option<Value> =
        sqlx::query_scalar(r#"select value from core.setting where section = 'brigade'"#)
            .fetch_optional(pool)
            .await?;
    Ok(value
        .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default())
}

struct NoticeLetter {
    number: String,
    incident_id: String,
    dispatch_number: String,
    alarm_keyword: String,
    alarmed_at: DateTime<Utc>,
    location: String,
    offense_key: String,
    debtors: Value,
    positions: Value,
    reasoning: String,
    remedy: String,
    cash_reference: String,
    issued_at: Option<DateTime<Utc>>,
    issued_by: Option<String>,
    due_on: Option<String>,
    payments: Value,
    reminders: Value,
    guests_not_charged: i32,
    amends_id: Option<String>,
    amends_number: Option<String>,
    pdf: Option<Vec<u8>>,
}

async fn load_notice_letter<'e, E>(executor: E, id: Uuid) -> ApiResult<NoticeLetter>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let row = sqlx::query(
        r#"select number, incident_id, dispatch_number, alarm_keyword, alarmed_at, location, offense_key,
                  debtors, positions, reasoning, remedy, cash_reference, issued_at, issued_by, due_on,
                  payments, reminders, guests_not_charged, amends_id, amends_number, pdf
           from cost_recovery.notice where id = $1"#,
    )
    .bind(id)
    .fetch_optional(executor)
    .await?
    .ok_or_else(ForgaError::not_found)?;
    Ok(NoticeLetter {
        number: row.get("number"),
        incident_id: row.get("incident_id"),
        dispatch_number: row.get("dispatch_number"),
        alarm_keyword: row.get("alarm_keyword"),
        alarmed_at: row.get("alarmed_at"),
        location: row.get("location"),
        offense_key: row.get("offense_key"),
        debtors: row.get("debtors"),
        positions: row.get("positions"),
        reasoning: row.get("reasoning"),
        remedy: row.get("remedy"),
        cash_reference: row.get("cash_reference"),
        issued_at: row.get("issued_at"),
        issued_by: row.get("issued_by"),
        due_on: row.get("due_on"),
        payments: row.get("payments"),
        reminders: row.get("reminders"),
        guests_not_charged: row.get("guests_not_charged"),
        amends_id: row.get("amends_id"),
        amends_number: row.get("amends_number"),
        pdf: row.get("pdf"),
    })
}

async fn paid_before(pool: &PgPool, n: &NoticeLetter) -> ApiResult<f64> {
    if n.amends_id.is_none() || n.issued_at.is_some() {
        return Ok(0.0);
    }
    let Some(amends_id) = n.amends_id.as_deref().and_then(|s| Uuid::parse_str(s).ok()) else {
        return Ok(0.0);
    };
    let payments: Option<Value> =
        sqlx::query_scalar("select payments from cost_recovery.notice where id = $1")
            .bind(amends_id)
            .fetch_optional(pool)
            .await?;
    Ok(payments.as_ref().map(paid_of).unwrap_or(0.0))
}

fn letter_head_blocks(n: &NoticeLetter, config: &Config, brigade: &str, date: &str) -> Vec<Block> {
    let authority = if config.authority.is_empty() {
        brigade
    } else {
        &config.authority
    };
    let mut head_lines = vec![authority.to_string()];
    if !config.authority_address.is_empty() {
        head_lines.extend(config.authority_address.lines().map(str::to_string));
    }
    let mut right = vec![
        format!("Datum: {}", german_date(date)),
        format!("Aktenzeichen: {}", n.number),
    ];
    if !n.cash_reference.is_empty() {
        right.push(format!("Kassenzeichen: {}", n.cash_reference));
    }
    let mut blocks = vec![
        Block::Lines(head_lines),
        Block::Right(right.join("\n")),
        Block::Spacer(10.0),
    ];
    if let Some(debtors) = n.debtors.as_array() {
        let lines: Vec<String> = debtors.iter().map(address).filter(|a| !a.is_empty()).collect();
        if !lines.is_empty() {
            blocks.push(Block::Lines(lines));
            blocks.push(Block::Spacer(6.0));
        }
    }
    blocks
}

fn signature_block(name: Option<&str>, config: &Config) -> Block {
    let person = name
        .map(without_role)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(Name der erlassenden Person)".into());
    let text = if config.signer.is_empty() {
        format!("\n\n{person}")
    } else {
        format!("\n\n{person}\n{}", config.signer)
    };
    Block::Paragraph(text)
}

/// Renders the notice letter (Nest `renderPdf`); used for preview, issue storage and GET pdf.
async fn render_notice_pdf(pool: &PgPool, n: &NoticeLetter, config: &Config, paid_before: f64) -> ApiResult<Vec<u8>> {
    let brigade = brigade_name(pool).await?;
    let offense = config.offense(&n.offense_key);
    let total = total_of(&n.positions);
    let date = n
        .issued_at
        .map(berlin_date)
        .unwrap_or_else(berlin_today);
    let alarm_day = berlin_date(n.alarmed_at);
    let incident = load_incident(pool, &n.incident_id).await.ok();
    let departed = incident.as_ref().and_then(|i| {
        i.reports
            .iter()
            .filter_map(|r| r.departed_at.as_ref())
            .min()
            .cloned()
    });
    let returned = incident.as_ref().and_then(|i| {
        i.reports
            .iter()
            .map(|r| r.returned_at.as_str())
            .max()
            .map(str::to_string)
    });
    let at = |value: &str| {
        let day = DateTime::parse_from_rfc3339(value)
            .ok()
            .map(|d| berlin_date(d.with_timezone(&Utc)))
            .unwrap_or_default();
        if day == alarm_day {
            format!("{} Uhr", time_berlin(value))
        } else {
            format!("{} {} Uhr", german_date(&day), time_berlin(value))
        }
    };
    let mut times = vec![format!(
        "Alarmierung {} Uhr",
        time_berlin(&n.alarmed_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    )];
    if let Some(d) = &departed {
        times.push(format!("Ausrücken {}", at(d)));
    }
    if let Some(r) = &returned {
        times.push(format!("Rückkehr {}", at(r)));
    }

    let remaining = round2(total - paid_before);
    let account = format!(
        "{}{}",
        if config.bank_account.is_empty() {
            String::new()
        } else {
            format!(" auf das Konto {}", config.bank_account)
        },
        if n.cash_reference.is_empty() {
            String::new()
        } else {
            format!(" unter Angabe des Kassenzeichens {}", n.cash_reference)
        }
    );
    let due = n.due_on.as_deref().map(german_date).unwrap_or_else(|| "…".into());
    let payment_text = if paid_before == 0.0 {
        format!("Der Betrag ist bis zum {due} zu zahlen{account}.")
    } else if remaining > 0.0 {
        format!("Der noch offene Betrag von {} ist bis zum {due} zu zahlen{account}.", euro(remaining))
    } else if remaining < 0.0 {
        format!("Der zu viel gezahlte Betrag von {} wird erstattet.", euro(-remaining))
    } else {
        "Der Betrag ist durch die bisherigen Zahlungen beglichen.".into()
    };

    let vehicle_rounding = config.vehicle_rounding();
    let rounding = if vehicle_rounding == config.rounding {
        format!("Die Zeiten werden {} berechnet.", rounding_text(&config.rounding))
    } else {
        format!(
            "Die Zeiten des Personals werden {}, die der Fahrzeuge {} berechnet.",
            rounding_text(&config.rounding),
            rounding_text(vehicle_rounding)
        )
    };

    let title_kind = if n.amends_id.is_some() {
        "Änderungsbescheid"
    } else {
        "Kostenbescheid"
    };
    let title = if n.issued_at.is_some() {
        title_kind.to_string()
    } else {
        format!("{title_kind} (Entwurf)")
    };

    let mut blocks = letter_head_blocks(n, config, &brigade, &date);
    blocks.push(Block::Title(title));
    if let Some(amends_number) = &n.amends_number {
        blocks.push(Block::Paragraph(format!(
            "Der Kostenbescheid {amends_number} wird aufgehoben und durch diesen Bescheid ersetzt."
        )));
    }
    let location = clean_location(&n.location);
    blocks.push(Block::Paragraph(format!(
        "Feuerwehreinsatz am {}{} ({}, Einsatz-Nr. {})",
        german_date(&alarm_day),
        if location.is_empty() {
            String::new()
        } else {
            format!(" in {location}")
        },
        n.alarm_keyword,
        n.dispatch_number
    )));
    blocks.push(Block::Small(times.join(" · ")));
    blocks.push(Block::Heading("Rechtsgrundlage".into()));
    let legal = [
        offense
            .map(|o| format!("{} ({})", o.legal_basis, o.name_de))
            .unwrap_or_else(|| config.default_legal_basis.clone()),
        config.regulation.clone(),
        config.statute.clone(),
    ]
    .into_iter()
    .filter(|t| !t.trim().is_empty())
    .collect::<Vec<_>>()
    .join("; ");
    blocks.push(Block::Paragraph(format!("{legal}.")));
    blocks.push(Block::Heading("Kosten".into()));

    let mut table_rows = Vec::new();
    if let Some(positions) = n.positions.as_array() {
        for p in positions {
            let label = p.get("label").and_then(Value::as_str).unwrap_or("").to_string();
            let reason = p.get("reason").and_then(Value::as_str).unwrap_or("");
            let computed = p.get("computedAmount").and_then(Value::as_f64);
            let amount = p.get("amount").and_then(Value::as_f64).unwrap_or(0.0);
            let cell = if !reason.is_empty()
                && computed.is_some_and(|c| round2(amount) != round2(c))
            {
                format!("{label}\n{reason}")
            } else {
                label
            };
            table_rows.push(vec![
                cell,
                quantity_text(p),
                euro(p.get("rate").and_then(Value::as_f64).unwrap_or(0.0)),
                euro(amount),
            ]);
        }
    }
    table_rows.push(vec![
        "Gesamtbetrag".into(),
        String::new(),
        String::new(),
        euro(total),
    ]);
    if paid_before != 0.0 {
        table_rows.push(vec![
            format!(
                "Bereits gezahlt (auf {})",
                n.amends_number.as_deref().unwrap_or("den ersetzten Bescheid")
            ),
            String::new(),
            String::new(),
            euro(-paid_before),
        ]);
        table_rows.push(vec![
            if remaining < 0.0 {
                "Zu erstatten".into()
            } else {
                "Noch zu zahlen".into()
            },
            String::new(),
            String::new(),
            euro(remaining.abs()),
        ]);
    }
    blocks.push(Block::Table {
        headers: vec![
            "Position".into(),
            "Menge".into(),
            "Satz".into(),
            "Betrag".into(),
        ],
        rows: table_rows,
    });
    blocks.push(Block::Small(rounding));
    if n.guests_not_charged > 0 {
        let guest_text = if n.guests_not_charged == 1 {
            "1 Gast ohne Personalakte wurde nicht berechnet.".into()
        } else {
            format!(
                "{} Gäste ohne Personalakte wurden nicht berechnet.",
                n.guests_not_charged
            )
        };
        blocks.push(Block::Small(guest_text));
    }
    blocks.push(Block::Paragraph(payment_text));
    let debtor_count = n.debtors.as_array().map(|a| a.len()).unwrap_or(0);
    if debtor_count > 1 && !config.joint_liability.trim().is_empty() {
        blocks.push(Block::Paragraph(config.joint_liability.clone()));
    }
    blocks.push(Block::Heading("Begründung".into()));
    blocks.push(Block::Paragraph(n.reasoning.clone()));
    blocks.push(Block::Heading("Rechtsbehelfsbelehrung".into()));
    blocks.push(Block::Paragraph(n.remedy.clone()));
    blocks.push(signature_block(n.issued_by.as_deref(), config));

    Ok(documents::render_letter_pdf(&LetterOptions {
        title: format!("{title_kind} {}", n.number),
        brigade,
        language: "de".into(),
        date_label: german_date(&date),
        blocks,
        attachments: vec![],
    }))
}

async fn render_reminder_pdf(
    pool: &PgPool,
    n: &NoticeLetter,
    config: &Config,
    reminder: &Value,
) -> ApiResult<Vec<u8>> {
    let brigade = brigade_name(pool).await?;
    let total = total_of(&n.positions);
    let paid = paid_of(&n.payments);
    let open = round2(total - paid);
    let today = berlin_today();
    let reminder_date = reminder
        .get("date")
        .and_then(Value::as_str)
        .unwrap_or(today.as_str());
    let new_due = reminder.get("dueOn").and_then(Value::as_str).unwrap_or("");
    let text = config
        .reminder
        .text
        .replace("{number}", &n.number)
        .replace(
            "{issuedOn}",
            &n.issued_at
                .map(|d| german_date(&berlin_date(d)))
                .unwrap_or_default(),
        )
        .replace("{total}", &euro(total))
        .replace("{open}", &euro(open))
        .replace(
            "{dueOn}",
            &n.due_on.as_deref().map(german_date).unwrap_or_default(),
        )
        .replace("{newDueOn}", &german_date(new_due));

    let mut blocks = letter_head_blocks(n, config, &brigade, reminder_date);
    blocks.push(Block::Title(config.reminder.title.clone()));
    blocks.push(Block::Paragraph(format!(
        "Kostenbescheid {} – Feuerwehreinsatz am {} ({}, Einsatz-Nr. {})",
        n.number,
        german_date(&berlin_date(n.alarmed_at)),
        n.alarm_keyword,
        n.dispatch_number
    )));
    blocks.push(Block::Paragraph(text));
    blocks.push(Block::Table {
        headers: vec!["Betrag".into(), String::new()],
        rows: vec![
            vec!["Festgesetzter Betrag".into(), euro(total)],
            vec!["Bisher gezahlt".into(), euro(paid)],
            vec!["Offener Betrag".into(), euro(open)],
        ],
    });
    if !config.bank_account.is_empty() || !n.cash_reference.is_empty() {
        blocks.push(Block::Paragraph(format!(
            "Bitte überweisen Sie den Betrag{}{}.",
            if config.bank_account.is_empty() {
                String::new()
            } else {
                format!(" auf das Konto {}", config.bank_account)
            },
            if n.cash_reference.is_empty() {
                String::new()
            } else {
                format!(" unter Angabe des Kassenzeichens {}", n.cash_reference)
            }
        )));
    }
    let by = reminder.get("by").and_then(Value::as_str);
    blocks.push(signature_block(by, config));

    Ok(documents::render_letter_pdf(&LetterOptions {
        title: config.reminder.title.clone(),
        brigade,
        language: "de".into(),
        date_label: german_date(reminder_date),
        blocks,
        attachments: vec![],
    }))
}

/// Builds and optionally returns stored PDF bytes for issue persistence.
pub async fn notice_pdf_bytes(pool: &PgPool, id: Uuid) -> ApiResult<(String, Vec<u8>)> {
    let n = load_notice_letter(pool, id).await?;
    if let Some(pdf) = &n.pdf {
        return Ok((n.number.clone(), pdf.clone()));
    }
    let config = load_config(pool).await?;
    let paid = paid_before(pool, &n).await?;
    let data = render_notice_pdf(pool, &n, &config, paid).await?;
    Ok((n.number, data))
}

/// Renders PDF for storing at issue time. `paid_before` is computed before `issuedAt` is set (Nest).
/// Reads the notice via `conn` so it sees uncommitted issued fields in the same transaction.
pub async fn render_for_issue(
    conn: &mut PgConnection,
    pool: &PgPool,
    id: Uuid,
    paid_before_amount: f64,
) -> ApiResult<Vec<u8>> {
    let n = load_notice_letter(&mut *conn, id).await?;
    let config = load_config(pool).await?;
    render_notice_pdf(pool, &n, &config, paid_before_amount).await
}

/// Paid on the notice an amendment replaces, while the amendment is not issued yet (Nest `paidBefore`).
pub async fn paid_on_original(pool: &PgPool, amends_id: Option<&str>, issued_at: Option<DateTime<Utc>>) -> ApiResult<f64> {
    if amends_id.is_none() || issued_at.is_some() {
        return Ok(0.0);
    }
    let Some(amends_id) = amends_id.and_then(|s| Uuid::parse_str(s).ok()) else {
        return Ok(0.0);
    };
    let payments: Option<Value> =
        sqlx::query_scalar("select payments from cost_recovery.notice where id = $1")
            .bind(amends_id)
            .fetch_optional(pool)
            .await?;
    Ok(payments.as_ref().map(paid_of).unwrap_or(0.0))
}

async fn notice_pdf(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let (number, data) = notice_pdf_bytes(&auth.db.pool, id).await?;
    Ok(documents::file_response(
        data,
        PDF_CONTENT_TYPE,
        &format!("Kostenbescheid_{number}.pdf"),
        true,
    ))
}

async fn reminder_pdf(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, index)): Path<(String, String)>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let n = load_notice_letter(&auth.db.pool, id).await?;
    let reminders = n.reminders.as_array().cloned().unwrap_or_default();
    let idx = index.parse::<usize>().ok().or_else(|| {
        if reminders.is_empty() {
            None
        } else {
            Some(reminders.len() - 1)
        }
    });
    let Some(index) = idx.filter(|i| *i < reminders.len()) else {
        return Err(ForgaError::new(
            axum::http::StatusCode::NOT_FOUND,
            "cost-recovery.noReminder",
        ));
    };
    let config = load_config(&auth.db.pool).await?;
    let data = render_reminder_pdf(&auth.db.pool, &n, &config, &reminders[index]).await?;
    Ok(documents::file_response(
        data,
        PDF_CONTENT_TYPE,
        &format!("Zahlungserinnerung_{}.pdf", n.number),
        true,
    ))
}
