//! PDF/XLSX export of the processing register (Nest `register-export.ts`).

use forga_core::documents::{self, Block, LetterOptions, StyledSheet};
use forga_core::error::{ApiResult, ForgaError};
use axum::http::StatusCode;
use serde_json::{json, Value};

fn t(text: &Value, language: &str) -> String {
    text.get(language)
        .and_then(Value::as_str)
        .or_else(|| text.get("de").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

fn join_loc(texts: Option<&Value>, language: &str, sep: &str) -> String {
    texts
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| t(v, language))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(sep)
        })
        .unwrap_or_default()
}

fn format_day(date: &str, language: &str) -> String {
    if date.is_empty() {
        return String::new();
    }
    let day = &date[..date.len().min(10)];
    let parts: Vec<&str> = day.split('-').collect();
    if parts.len() == 3 && language == "de" {
        format!("{}.{}.{}", parts[2], parts[1], parts[0])
    } else {
        day.to_string()
    }
}

fn reviewed_label(record: &Value, language: &str) -> String {
    match record.get("reviewedAt").and_then(Value::as_str) {
        Some(at) if !at.is_empty() => {
            let day = format_day(at, language);
            match record.get("reviewedBy").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                Some(by) => format!("{day} · {by}"),
                None => day,
            }
        }
        _ => {
            if language == "en" {
                "Draft".into()
            } else {
                "Entwurf".into()
            }
        }
    }
}

fn missing(language: &str) -> &'static str {
    if language == "en" {
        "[enter in the data protection settings]"
    } else {
        "[in den Einstellungen Datenschutz eintragen]"
    }
}

fn controller_lines(register: &Value, language: &str) -> String {
    let c = register.get("controller").cloned().unwrap_or(json!({}));
    let name = c
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| missing(language));
    let mut lines = vec![name.to_string()];
    if let Some(address) = c.get("address").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        lines.push(address.to_string());
    }
    if let Some(rep) = c.get("representedBy").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        lines.push(if language == "en" {
            format!("represented by {rep}")
        } else {
            format!("vertreten durch {rep}")
        });
    }
    lines.join("\n")
}

fn dpo_lines(register: &Value, language: &str) -> String {
    let d = register.get("dpo").cloned().unwrap_or(json!({}));
    let name = d
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| missing(language));
    let mut lines = vec![name.to_string()];
    for key in ["address", "email", "phone"] {
        if let Some(v) = d.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            lines.push(v.to_string());
        }
    }
    lines.join("\n")
}

fn activity_field_rows(activity: &Value, language: &str) -> Vec<(String, String)> {
    let record = activity.get("record").cloned().unwrap_or(json!({}));
    let none = if language == "en" { "none" } else { "keine" };
    let legal_open = if language == "en" {
        "to be decided with the DPO"
    } else {
        "mit dem DSB festlegen"
    };
    let recipients = activity
        .get("recipients")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|r| {
                    let name = t(r.get("name").unwrap_or(&json!({})), language);
                    match r.get("note").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        Some(note) => format!("{name} ({note})"),
                        None => name,
                    }
                })
                .collect::<Vec<_>>()
                .join("; ")
        })
        .unwrap_or_default();
    let legal = record
        .get("legalBasis")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let hint = activity
                .get("legalBasisHint")
                .map(|h| t(h, language))
                .unwrap_or_default();
            if hint.is_empty() {
                legal_open.to_string()
            } else if language == "en" {
                format!("{legal_open} (Hint: {hint})")
            } else {
                format!("{legal_open} (Hinweis: {hint})")
            }
        });
    let special = if activity.get("health").and_then(Value::as_bool).unwrap_or(false) {
        activity
            .get("healthNote")
            .map(|h| t(h, language))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if language == "en" {
                    "Special categories (Art. 9)".into()
                } else {
                    "Besondere Kategorien (Art. 9)".into()
                }
            })
    } else {
        "–".into()
    };
    let third_parties = if activity.get("thirdParties").and_then(Value::as_bool).unwrap_or(false) {
        if language == "en" {
            "Requests and documents may contain data of third parties (relatives, witnesses, injured parties)."
                .into()
        } else {
            "Anfragen und Unterlagen können Daten Dritter enthalten (Angehörige, Zeugen, Geschädigte)."
                .into()
        }
    } else {
        "–".into()
    };
    let mut rows = vec![
        (
            if language == "en" { "Purpose" } else { "Zweck" }.into(),
            t(activity.get("purpose").unwrap_or(&json!({})), language),
        ),
        (
            if language == "en" { "Data subjects" } else { "Betroffene" }.into(),
            {
                let s = join_loc(activity.get("subjects"), language, "; ");
                if s.is_empty() {
                    "–".into()
                } else {
                    s
                }
            },
        ),
        (
            if language == "en" { "Data" } else { "Daten" }.into(),
            {
                let s = join_loc(activity.get("categories"), language, "; ");
                if s.is_empty() {
                    "–".into()
                } else {
                    s
                }
            },
        ),
        (
            if language == "en" {
                "Special categories (Art. 9)"
            } else {
                "Besondere Kategorien (Art. 9)"
            }
            .into(),
            special,
        ),
        (
            if language == "en" {
                "Data of third parties"
            } else {
                "Daten Dritter"
            }
            .into(),
            third_parties,
        ),
        (
            if language == "en" { "Recipients" } else { "Empfänger" }.into(),
            if recipients.is_empty() {
                "–".into()
            } else {
                recipients
            },
        ),
        (
            if language == "en" { "Third country" } else { "Drittland" }.into(),
            record
                .get("thirdCountry")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(none)
                .to_string(),
        ),
        (
            if language == "en" { "Erasure period" } else { "Löschfrist" }.into(),
            t(activity.get("retention").unwrap_or(&json!({})), language),
        ),
        (
            if language == "en" {
                "Legal basis"
            } else {
                "Rechtsgrundlage"
            }
            .into(),
            legal,
        ),
    ];
    if activity.get("health").and_then(Value::as_bool).unwrap_or(false) {
        rows.push((
            if language == "en" { "Hint" } else { "Hinweis" }.into(),
            if language == "en" {
                "Check whether a data protection impact assessment is needed (Art. 35 GDPR): health data (Art. 9)."
                    .into()
            } else {
                "Prüfen, ob eine Datenschutz-Folgenabschätzung nötig ist (Art. 35 DSGVO): Gesundheitsdaten (Art. 9)."
                    .into()
            },
        ));
    }
    rows
}

pub(crate) fn render_register_pdf(register: &Value, language: &str, dpia: bool, today: &str) -> Vec<u8> {
    let title = if dpia {
        if language == "en" {
            "Information for a data protection impact assessment"
        } else {
            "Angaben für eine Datenschutz-Folgenabschätzung"
        }
    } else if language == "en" {
        "Record of processing activities"
    } else {
        "Verzeichnis von Verarbeitungstätigkeiten"
    };
    let subtitle = if dpia {
        if language == "en" {
            "under Art. 35 GDPR"
        } else {
            "nach Art. 35 DSGVO"
        }
    } else if language == "en" {
        "under Art. 30(1) GDPR"
    } else {
        "nach Art. 30 Abs. 1 DSGVO"
    };
    let intro = if dpia {
        if language == "en" {
            "Extract of the record of processing activities: the activities with health data. Whether an impact assessment is needed is decided by the controller with the DPO; f.orga only provides the information."
        } else {
            "Auszug aus dem Verzeichnis: Tätigkeiten mit Gesundheitsdaten. Ob eine Folgenabschätzung nötig ist, entscheidet der Verantwortliche mit dem DSB; f.orga liefert nur die Angaben."
        }
    } else if language == "en" {
        "Draft from f.orga: purposes, categories, periods and technical recipients come from the application; the municipality adds the legal basis and further recipients."
    } else {
        "Entwurf aus f.orga: Zwecke, Kategorien, Fristen und technische Empfänger kommen aus der Anwendung; Rechtsgrundlage und weitere Empfänger ergänzt die Gemeinde."
    };

    let activities = register
        .get("activities")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut blocks = vec![
        Block::Title(format!("{title} {subtitle}")),
        Block::Small(intro.into()),
        Block::Heading(if language == "en" { "Controller" } else { "Verantwortlicher" }.into()),
        Block::Lines(controller_lines(register, language).lines().map(str::to_string).collect()),
        Block::Heading(
            if language == "en" {
                "Data protection officer"
            } else {
                "Datenschutzbeauftragter"
            }
            .into(),
        ),
        Block::Lines(dpo_lines(register, language).lines().map(str::to_string).collect()),
        Block::Heading(if language == "en" { "Overview" } else { "Übersicht" }.into()),
        Block::Table {
            headers: vec![
                if language == "en" { "Activity" } else { "Tätigkeit" }.into(),
                if language == "en" { "Module" } else { "Modul" }.into(),
                if language == "en" { "Data subjects" } else { "Betroffene" }.into(),
                if language == "en" { "Special" } else { "Art. 9" }.into(),
                if language == "en" { "Reviewed" } else { "Geprüft" }.into(),
            ],
            rows: activities
                .iter()
                .map(|a| {
                    let health = a.get("health").and_then(Value::as_bool).unwrap_or(false);
                    let special = if health {
                        a.get("healthNote")
                            .map(|h| t(h, language))
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "✓".into())
                    } else {
                        "–".into()
                    };
                    let subjects = join_loc(a.get("subjects"), language, ", ");
                    vec![
                        t(a.get("name").unwrap_or(&json!({})), language),
                        t(
                            a.get("module").and_then(|m| m.get("name")).unwrap_or(&json!({})),
                            language,
                        ),
                        if subjects.is_empty() {
                            "–".into()
                        } else {
                            subjects
                        },
                        special,
                        reviewed_label(a.get("record").unwrap_or(&json!({})), language),
                    ]
                })
                .collect(),
        },
    ];

    for (index, activity) in activities.iter().enumerate() {
        let name = t(activity.get("name").unwrap_or(&json!({})), language);
        let module = t(
            activity.get("module").and_then(|m| m.get("name")).unwrap_or(&json!({})),
            language,
        );
        let reviewed = reviewed_label(activity.get("record").unwrap_or(&json!({})), language);
        let reviewed_word = if language == "en" { "Reviewed" } else { "Geprüft" };
        blocks.push(Block::Heading(format!(
            "{}. {name} ({module}) – {reviewed_word}: {reviewed}",
            index + 1
        )));
        let mut kv = activity_field_rows(activity, language);
        if let Some(remarks) = activity
            .get("record")
            .and_then(|r| r.get("remarks"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            kv.push((
                if language == "en" { "Remarks" } else { "Bemerkungen" }.into(),
                remarks.to_string(),
            ));
        }
        blocks.push(Block::KeyValue(kv));
    }

    if let Some(general) = register.get("general").and_then(Value::as_array) {
        if !general.is_empty() {
            blocks.push(Block::Heading(
                if language == "en" {
                    "Recipients for all activities"
                } else {
                    "Empfänger für alle Tätigkeiten"
                }
                .into(),
            ));
            blocks.push(Block::Bullets(
                general
                    .iter()
                    .map(|r| {
                        let name = r.get("name").and_then(Value::as_str).unwrap_or("");
                        match r.get("note").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            Some(note) => format!("{name} ({note})"),
                            None => name.to_string(),
                        }
                    })
                    .collect(),
            ));
        }
    }
    if let Some(processors) = register.get("processors").and_then(Value::as_array) {
        if !processors.is_empty() {
            blocks.push(Block::Heading(
                if language == "en" {
                    "Technical recipients and processors"
                } else {
                    "Technische Empfänger und Auftragsverarbeiter"
                }
                .into(),
            ));
            blocks.push(Block::Bullets(
                processors
                    .iter()
                    .map(|r| t(r.get("name").unwrap_or(&json!({})), language))
                    .collect(),
            ));
        }
    }
    blocks.push(Block::Heading(
        if language == "en" {
            "Technical and organisational measures (Art. 32)"
        } else {
            "Technische und organisatorische Maßnahmen (Art. 32)"
        }
        .into(),
    ));
    let measures = register
        .get("measures")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    blocks.push(Block::Table {
        headers: vec![
            if language == "en" { "Measure" } else { "Maßnahme" }.into(),
            if language == "en" { "State" } else { "Stand" }.into(),
        ],
        rows: measures
            .iter()
            .map(|m| {
                vec![
                    t(m.get("title").unwrap_or(&json!({})), language),
                    t(m.get("value").unwrap_or(&json!({})), language),
                ]
            })
            .collect(),
    });

    let brigade = register
        .get("controller")
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    documents::render_letter_pdf(&LetterOptions {
        title: title.into(),
        brigade,
        language: language.into(),
        date_label: format_day(today, language),
        blocks,
        attachments: vec![],
    })
}

pub(crate) fn render_register_xlsx(
    register: &Value,
    language: &str,
    dpia: bool,
    today: &str,
) -> ApiResult<Vec<u8>> {
    let title = if dpia {
        if language == "en" {
            "Information for a data protection impact assessment under Art. 35 GDPR"
        } else {
            "Angaben für eine Datenschutz-Folgenabschätzung nach Art. 35 DSGVO"
        }
    } else if language == "en" {
        "Record of processing activities under Art. 30(1) GDPR"
    } else {
        "Verzeichnis von Verarbeitungstätigkeiten nach Art. 30 Abs. 1 DSGVO"
    };
    let controller = register
        .get("controller")
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| missing(language));
    let dpo = register
        .get("dpo")
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| missing(language));
    let controller_label = if language == "en" { "Controller" } else { "Verantwortlicher" };
    let dpo_label = if language == "en" {
        "Data protection officer"
    } else {
        "Datenschutzbeauftragter"
    };
    let subtitle = format!(
        "{controller_label}: {controller} · {dpo_label}: {dpo} · {}",
        format_day(today, language)
    );
    let activities = register
        .get("activities")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut headers = vec![
        if language == "en" { "Activity" } else { "Tätigkeit" }.into(),
        if language == "en" { "Module" } else { "Modul" }.into(),
    ];
    headers.extend(
        if language == "en" {
            [
                "Purpose",
                "Data subjects",
                "Data",
                "Special categories (Art. 9)",
                "Data of third parties",
                "Recipients",
                "Third country",
                "Erasure period",
                "Legal basis",
            ]
        } else {
            [
                "Zweck",
                "Betroffene",
                "Daten",
                "Besondere Kategorien (Art. 9)",
                "Daten Dritter",
                "Empfänger",
                "Drittland",
                "Löschfrist",
                "Rechtsgrundlage",
            ]
        }
        .into_iter()
        .map(str::to_string),
    );
    headers.push(if language == "en" { "Remarks" } else { "Bemerkungen" }.into());
    headers.push(if language == "en" { "Reviewed" } else { "Geprüft" }.into());

    let rows: Vec<Vec<String>> = activities
        .iter()
        .map(|a| {
            let fields = activity_field_rows(a, language);
            let mut row = vec![
                t(a.get("name").unwrap_or(&json!({})), language),
                t(
                    a.get("module").and_then(|m| m.get("name")).unwrap_or(&json!({})),
                    language,
                ),
            ];
            for (_, value) in fields.iter().take(9) {
                row.push(value.clone());
            }
            row.push(
                a.get("record")
                    .and_then(|r| r.get("remarks"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            );
            row.push(reviewed_label(a.get("record").unwrap_or(&json!({})), language));
            row
        })
        .collect();

    let mut recipient_rows = Vec::new();
    for a in &activities {
        let activity_name = t(a.get("name").unwrap_or(&json!({})), language);
        if let Some(recipients) = a.get("recipients").and_then(Value::as_array) {
            for r in recipients {
                let name = t(r.get("name").unwrap_or(&json!({})), language);
                let label = match r.get("note").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    Some(note) => format!("{name} ({note})"),
                    None => name,
                };
                let source = match r.get("source").and_then(Value::as_str) {
                    Some("municipality") => {
                        if language == "en" {
                            "Municipality"
                        } else {
                            "Gemeinde"
                        }
                    }
                    Some("general") => {
                        if language == "en" {
                            "all activities"
                        } else {
                            "alle Tätigkeiten"
                        }
                    }
                    Some("token") => {
                        if language == "en" {
                            "API token"
                        } else {
                            "API-Token"
                        }
                    }
                    Some("processor") => {
                        if language == "en" {
                            "Configuration"
                        } else {
                            "Konfiguration"
                        }
                    }
                    _ => {
                        if language == "en" {
                            "Module"
                        } else {
                            "Modul"
                        }
                    }
                };
                recipient_rows.push(vec![activity_name.clone(), label, source.into()]);
            }
        }
    }
    if let Some(general) = register.get("general").and_then(Value::as_array) {
        let general_label = if language == "en" {
            "all activities"
        } else {
            "alle Tätigkeiten"
        };
        for r in general {
            let name = r.get("name").and_then(Value::as_str).unwrap_or("");
            let label = match r.get("note").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                Some(note) => format!("{name} ({note})"),
                None => name.to_string(),
            };
            recipient_rows.push(vec![general_label.into(), label, general_label.into()]);
        }
    }

    let measures = register
        .get("measures")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let measure_rows: Vec<Vec<String>> = measures
        .iter()
        .map(|m| {
            vec![
                t(m.get("title").unwrap_or(&json!({})), language),
                t(m.get("value").unwrap_or(&json!({})), language),
            ]
        })
        .collect();

    let sheets = [
        StyledSheet {
            name: if language == "en" {
                "Register".into()
            } else {
                "Verzeichnis".into()
            },
            title: title.into(),
            subtitle: subtitle.clone(),
            headers,
            rows,
            widths: vec![26.0, 16.0, 40.0, 30.0, 40.0, 26.0, 40.0, 16.0, 34.0, 34.0, 30.0, 18.0],
            purpose: None,
            footer: None, numeric: Vec::new() },
        StyledSheet {
            name: if language == "en" {
                "Recipients".into()
            } else {
                "Empfänger".into()
            },
            title: if language == "en" {
                "Recipients".into()
            } else {
                "Empfänger".into()
            },
            subtitle: subtitle.clone(),
            headers: vec![
                if language == "en" { "Activity" } else { "Tätigkeit" }.into(),
                if language == "en" { "Recipients" } else { "Empfänger" }.into(),
                if language == "en" { "Source" } else { "Herkunft" }.into(),
            ],
            rows: recipient_rows,
            widths: vec![30.0, 60.0, 18.0],
            purpose: None,
            footer: None, numeric: Vec::new() },
        StyledSheet {
            name: if language == "en" {
                "Technical measures".into()
            } else {
                "Technische Maßnahmen".into()
            },
            title: if language == "en" {
                "Technical and organisational measures (Art. 32)".into()
            } else {
                "Technische und organisatorische Maßnahmen (Art. 32)".into()
            },
            subtitle,
            headers: vec![
                if language == "en" { "Measure" } else { "Maßnahme" }.into(),
                if language == "en" { "State" } else { "Stand" }.into(),
            ],
            rows: measure_rows,
            widths: vec![26.0, 100.0],
            purpose: None,
            footer: None, numeric: Vec::new() },
    ];
    documents::render_styled_workbook(&sheets).map_err(|_| {
        ForgaError::new(StatusCode::SERVICE_UNAVAILABLE, "privacy.generationFailed")
    })
}
