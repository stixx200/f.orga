//! Masterdata person describe + erasure (Nest `MasterdataDescription` / `MasterdataErasure`).

use forga_core::person_data::{
    self, AnonymizeContext, DescribeContext, ErasureArea, ErasureAreaInput, ErasureContext, ErasureOutcome,
    LocalizedText, PersonDataBlock, PersonDataRecords, PersonDataSection,
};
use serde_json::Value;
use sqlx::{PgPool, Row};

const EMPTY_DRIVER_LICENSE: &str = r#"{"classes":[],"documentExpiresOn":null,"lastCheckedOn":null,"lastCheckMethod":null,"legacyCheckedOn":null,"expiryToVerify":false}"#;

fn say(ctx: &DescribeContext, de: &str, en: &str) -> String {
    ctx.t(de, en)
}

fn gender(ctx: &DescribeContext, g: &str) -> Option<String> {
    match g {
        "female" => Some(say(ctx, "weiblich", "female")),
        "male" => Some(say(ctx, "männlich", "male")),
        "diverse" => Some(say(ctx, "divers", "diverse")),
        _ => None,
    }
}

fn employment(ctx: &DescribeContext, e: &str) -> String {
    match e {
        "career-higher" => say(ctx, "hauptamtlich, höherer Dienst", "career, higher service"),
        "career-elevated" => say(ctx, "hauptamtlich, gehobener Dienst", "career, elevated service"),
        "career-intermediate" => say(ctx, "hauptamtlich, mittlerer Dienst", "career, intermediate service"),
        "fire-service-employee" => say(ctx, "Beschäftigte(r) der Feuerwehr", "employee of the fire service"),
        "administration-employee" => say(ctx, "Beschäftigte(r) der Verwaltung", "employee of the administration"),
        _ => say(ctx, "ehrenamtlich", "volunteer"),
    }
}

fn status(ctx: &DescribeContext, s: &str) -> String {
    match s {
        "probation" => say(ctx, "Probezeit", "probation"),
        "active" => say(ctx, "aktiv", "active"),
        "passive" => say(ctx, "passiv", "passive"),
        "youth" => say(ctx, "Jugendfeuerwehr", "youth fire brigade"),
        "veterans" => say(ctx, "Altersabteilung", "veterans"),
        "left" => say(ctx, "ausgeschieden", "left"),
        _ => s.to_string(),
    }
}

fn result_label(ctx: &DescribeContext, r: &str) -> String {
    match r {
        "passed" => say(ctx, "bestanden", "passed"),
        "failed" => say(ctx, "nicht bestanden", "failed"),
        _ => r.to_string(),
    }
}

fn nomination_status(ctx: &DescribeContext, s: &str) -> String {
    match s {
        "nominated" => say(ctx, "vorgemerkt", "nominated"),
        "registered" => say(ctx, "angemeldet", "registered"),
        "confirmed" => say(ctx, "bestätigt", "confirmed"),
        "rejected" => say(ctx, "abgelehnt", "rejected"),
        "completed" => say(ctx, "erledigt", "completed"),
        "failed" => say(ctx, "nicht bestanden", "failed"),
        _ => s.to_string(),
    }
}

fn rest_reason(ctx: &DescribeContext, r: &str) -> String {
    match r {
        "dormant" => say(ctx, "Ruhen der Mitgliedschaft", "membership dormant"),
        "other-brigade" => say(ctx, "Dienst in einer anderen Feuerwehr", "service in another brigade"),
        _ => r.to_string(),
    }
}

fn method_label(ctx: &DescribeContext, m: &str) -> String {
    match m {
        "in-person" => say(ctx, "Vorlage bei der Feuerwehr", "presented to the brigade"),
        "transponder" => say(ctx, "Selbstkontrolle mit Transponder", "self-check with transponder"),
        "barcode" => say(ctx, "Selbstkontrolle mit Barcode", "self-check with barcode"),
        "legacy" => say(ctx, "Altdaten", "legacy data"),
        _ => m.to_string(),
    }
}

fn notes(value: Option<&str>) -> String {
    match value {
        Some(v) if !v.is_empty() => v.to_string(),
        _ => "–".into(),
    }
}

fn catalog_name(catalog: &std::collections::HashMap<String, String>, kind: &str, key: Option<&str>) -> String {
    match key {
        Some(k) if !k.is_empty() => catalog.get(&format!("{kind}:{k}")).cloned().unwrap_or_else(|| k.to_string()),
        _ => "–".into(),
    }
}

fn count_label(n: i64, de: (&str, &str), en: (&str, &str)) -> Option<LocalizedText> {
    if n == 0 {
        return None;
    }
    Some(LocalizedText::new(
        format!("{n} {}", if n == 1 { de.0 } else { de.1 }),
        format!("{n} {}", if n == 1 { en.0 } else { en.1 }),
    ))
}

fn join_parts(parts: Vec<Option<LocalizedText>>) -> LocalizedText {
    let present: Vec<_> = parts.into_iter().flatten().collect();
    LocalizedText::new(
        present.iter().map(|p| p.de.as_str()).collect::<Vec<_>>().join(", "),
        present.iter().map(|p| p.en.as_str()).collect::<Vec<_>>().join(", "),
    )
}

async fn describe_person(pool: PgPool, person_id: String, ctx: DescribeContext) -> Result<Vec<PersonDataSection>, sqlx::Error> {
    let person = sqlx::query(
        r#"select salutation, title, first_name, last_name, nickname, personnel_number,
                  birth_date::text as birth_date, birth_place, gender, street, postal_code, city,
                  phone_private, phone_mobile, phone_work, email, employment, employer, bank,
                  joined_on::text as joined_on, status, probation_ends_on::text as probation_ends_on,
                  probation_decided_on::text as probation_decided_on, admitted_on::text as admitted_on,
                  left_on::text as left_on, exit_reason, musician, notes, driver_license,
                  file_anonymized_at, anonymized_at
           from masterdata.person where id::text = $1"#,
    )
    .bind(&person_id)
    .fetch_optional(&pool)
    .await?;
    let Some(person) = person else {
        return Ok(vec![]);
    };

    let catalog: std::collections::HashMap<String, String> = sqlx::query("select kind, key, name from masterdata.catalog_entry")
        .fetch_all(&pool)
        .await?
        .into_iter()
        .map(|r| {
            let kind: String = r.get("kind");
            let key: String = r.get("key");
            let name: Value = r.get("name");
            let label = name
                .get(ctx.language.as_str())
                .or_else(|| name.get("de"))
                .and_then(|v| v.as_str())
                .unwrap_or(&key)
                .to_string();
            (format!("{kind}:{key}"), label)
        })
        .collect();
    let departments: std::collections::HashMap<String, String> =
        sqlx::query("select id::text as id, short_name from masterdata.department")
            .fetch_all(&pool)
            .await?
            .into_iter()
            .map(|r| (r.get("id"), r.get("short_name")))
            .collect();

    let mut rows = Vec::new();
    let mut add = |label: String, value: Option<String>| {
        if let Some(v) = value.filter(|s| !s.is_empty()) {
            rows.push((label, v));
        }
    };
    let name = [
        person.get::<Option<String>, _>("salutation"),
        person.get::<Option<String>, _>("title"),
        Some(person.get::<String, _>("first_name")),
        Some(person.get::<String, _>("last_name")),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    add(ctx.t("Name", "Name"), Some(name));
    add(ctx.t("Rufname", "Nickname"), person.get("nickname"));
    add(ctx.t("Personalnummer", "Personnel number"), person.get("personnel_number"));
    add(ctx.t("Geburtsdatum", "Date of birth"), Some(ctx.date(person.get::<Option<String>, _>("birth_date").as_deref())).filter(|s| s != "–"));
    add(ctx.t("Geburtsort", "Place of birth"), person.get("birth_place"));
    let gender_s: String = person.get("gender");
    if let Some(g) = gender(&ctx, &gender_s) {
        add(ctx.t("Geschlecht", "Gender"), Some(g));
    }
    let address = [
        person.get::<Option<String>, _>("street"),
        {
            let pc: Option<String> = person.get("postal_code");
            let city: Option<String> = person.get("city");
            let joined = [pc, city].into_iter().flatten().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
            if joined.is_empty() {
                None
            } else {
                Some(joined)
            }
        },
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(", ");
    add(ctx.t("Anschrift", "Address"), if address.is_empty() { None } else { Some(address) });
    add(ctx.t("Telefon privat", "Phone (private)"), person.get("phone_private"));
    add(ctx.t("Mobiltelefon", "Mobile phone"), person.get("phone_mobile"));
    add(ctx.t("Telefon dienstlich", "Phone (work)"), person.get("phone_work"));
    add(ctx.t("E-Mail-Adresse", "E-mail address"), person.get("email"));
    add(ctx.t("Beschäftigung", "Employment"), Some(employment(&ctx, &person.get::<String, _>("employment"))));
    if let Some(Value::Object(employer)) = person.get::<Option<Value>, _>("employer") {
        let parts: Vec<String> = [
            employer.get("name").and_then(|v| v.as_str()).map(str::to_string),
            employer.get("street").and_then(|v| v.as_str()).map(str::to_string),
            {
                let line = [employer.get("postalCode").and_then(|v| v.as_str()), employer.get("city").and_then(|v| v.as_str())]
                    .into_iter()
                    .flatten()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                if line.is_empty() {
                    None
                } else {
                    Some(line)
                }
            },
            employer.get("phone").and_then(|v| v.as_str()).map(str::to_string),
            employer.get("contact").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(|c| {
                ctx.t(&format!("Ansprechpartner: {c}"), &format!("contact: {c}"))
            }),
        ]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
        if !parts.is_empty() {
            add(ctx.t("Arbeitgeber", "Employer"), Some(parts.join(", ")));
        }
        if let Some(iban) = employer.get("iban").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            add(ctx.t("Bankverbindung des Arbeitgebers", "Bank account of the employer"), Some(ctx.iban(Some(iban))));
        }
        if let Some(from) = employer.get("lossOfEarningsAssignedFrom").and_then(|v| v.as_str()) {
            add(
                ctx.t("Verdienstausfall an den Arbeitgeber abgetreten ab", "Loss of earnings assigned to the employer from"),
                Some(ctx.date(Some(from))),
            );
        }
    }
    if let Some(Value::Object(bank)) = person.get::<Option<Value>, _>("bank") {
        if let Some(iban) = bank.get("iban").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            let holder = bank
                .get("accountHolder")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|h| ctx.t(&format!("Inhaber: {h}"), &format!("holder: {h}")));
            let value = [Some(ctx.iban(Some(iban))), holder].into_iter().flatten().collect::<Vec<_>>().join(", ");
            add(ctx.t("Bankverbindung", "Bank account"), Some(value));
        }
        let reference = |key: &str| bank.get(key).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string);
        let (partner, contract) = (reference("businessPartner"), reference("contractAccount"));
        if partner.is_some() || contract.is_some() {
            let value = [
                partner.map(|p| ctx.t(&format!("Geschäftspartner {p}"), &format!("business partner {p}"))),
                contract.map(|c| ctx.t(&format!("Vertragskonto {c}"), &format!("contract account {c}"))),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(", ");
            add(ctx.t("Geschäftspartnerkonto", "Business partner account"), Some(value));
        }
    }
    add(ctx.t("Eintritt", "Joined"), Some(ctx.date(person.get::<Option<String>, _>("joined_on").as_deref())).filter(|s| s != "–"));
    add(ctx.t("Status", "Status"), Some(status(&ctx, &person.get::<String, _>("status"))));
    add(ctx.t("Probezeit bis", "Probation until"), Some(ctx.date(person.get::<Option<String>, _>("probation_ends_on").as_deref())).filter(|s| s != "–"));
    add(ctx.t("Aufnahme entschieden am", "Admission decided on"), Some(ctx.date(person.get::<Option<String>, _>("probation_decided_on").as_deref())).filter(|s| s != "–"));
    add(ctx.t("Aufnahme", "Admitted"), Some(ctx.date(person.get::<Option<String>, _>("admitted_on").as_deref())).filter(|s| s != "–"));
    add(ctx.t("Austritt", "Left"), Some(ctx.date(person.get::<Option<String>, _>("left_on").as_deref())).filter(|s| s != "–"));
    add(
        ctx.t("Austrittsgrund", "Reason for leaving"),
        person
            .get::<Option<String>, _>("exit_reason")
            .map(|k| catalog_name(&catalog, "exit-reason", Some(&k)))
            .filter(|s| s != "–"),
    );
    add(ctx.t("Musiker", "Musician"), Some(ctx.yes_no(Some(person.get("musician")))));
    add(ctx.t("Bemerkungen (intern)", "Remarks (internal)"), person.get("notes"));

    let mut blocks = vec![PersonDataBlock::Fields {
        title: Some(ctx.t("Person", "Person")),
        rows,
    }];

    let memberships = sqlx::query(
        r#"select d.short_name, m."from"::text as from_day, m."to"::text as to_day, m."primary" as is_primary
           from masterdata.membership m
           join masterdata.department d on d.id = m.department_id
           where m.person_id::text = $1
           order by m."from" desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if !memberships.is_empty() {
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Mitgliedschaften", "Memberships")),
            columns: vec![
                ctx.t("Abteilung", "Department"),
                ctx.t("Von", "From"),
                ctx.t("Bis", "Until"),
                ctx.t("Art", "Kind"),
            ],
            rows: memberships
                .iter()
                .map(|m| {
                    vec![
                        m.get("short_name"),
                        ctx.date(m.get::<Option<String>, _>("from_day").as_deref()),
                        ctx.date(m.get::<Option<String>, _>("to_day").as_deref()),
                        if m.get::<bool, _>("is_primary") {
                            ctx.t("Stammabteilung", "primary department")
                        } else {
                            ctx.t("zusätzlich", "additional")
                        },
                    ]
                })
                .collect(),
            summary: vec![],
        });
    }

    let ranks = sqlx::query(
        r#"select rank, since::text as since, notes from masterdata.rank_assignment
           where person_id::text = $1 order by since desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if !ranks.is_empty() {
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Dienstgrade", "Ranks")),
            columns: vec![ctx.t("Dienstgrad", "Rank"), ctx.t("Seit", "Since"), ctx.t("Bemerkung", "Remark")],
            rows: ranks
                .iter()
                .map(|r| {
                    vec![
                        catalog_name(&catalog, "rank", r.get::<Option<String>, _>("rank").as_deref()),
                        ctx.date(r.get::<Option<String>, _>("since").as_deref()),
                        notes(r.get::<Option<String>, _>("notes").as_deref()),
                    ]
                })
                .collect(),
            summary: vec![],
        });
    }

    let qualifications = sqlx::query(
        r#"select qualification, acquired_on::text as acquired_on, valid_until::text as valid_until, notes
           from masterdata.person_qualification where person_id::text = $1 order by acquired_on desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if !qualifications.is_empty() {
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Qualifikationen", "Qualifications")),
            columns: vec![
                ctx.t("Qualifikation", "Qualification"),
                ctx.t("Erworben", "Acquired"),
                ctx.t("Gültig bis", "Valid until"),
                ctx.t("Bemerkung", "Remark"),
            ],
            rows: qualifications
                .iter()
                .map(|q| {
                    vec![
                        catalog_name(&catalog, "qualification", q.get::<Option<String>, _>("qualification").as_deref()),
                        ctx.date(q.get::<Option<String>, _>("acquired_on").as_deref()),
                        ctx.date(q.get::<Option<String>, _>("valid_until").as_deref()),
                        notes(q.get::<Option<String>, _>("notes").as_deref()),
                    ]
                })
                .collect(),
            summary: vec![],
        });
    }

    let attendances = sqlx::query(
        r#"select c.name as course_name, a.description, a.starts_on::text as starts_on, a.ends_on::text as ends_on,
                  a.result, a.location, a.notes
           from masterdata.course_attendance a
           join masterdata.course c on c.id = a.course_id
           where a.person_id::text = $1
           order by a.starts_on desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if !attendances.is_empty() {
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Lehrgänge", "Courses")),
            columns: vec![
                ctx.t("Lehrgang", "Course"),
                ctx.t("Von", "From"),
                ctx.t("Bis", "Until"),
                ctx.t("Ergebnis", "Result"),
                ctx.t("Ort", "Place"),
                ctx.t("Bemerkung", "Remark"),
            ],
            rows: attendances
                .iter()
                .map(|a| {
                    let name: Value = a.get("course_name");
                    let course = name.get(ctx.language.as_str()).or_else(|| name.get("de")).and_then(|v| v.as_str()).unwrap_or("?");
                    let description: String = a.get::<Option<String>, _>("description").unwrap_or_default();
                    let label = if description.is_empty() {
                        course.to_string()
                    } else {
                        format!("{course}: {description}")
                    };
                    vec![
                        label,
                        ctx.date(a.get::<Option<String>, _>("starts_on").as_deref()),
                        ctx.date(a.get::<Option<String>, _>("ends_on").as_deref()),
                        result_label(&ctx, &a.get::<String, _>("result")),
                        ctx.value(a.get::<Option<String>, _>("location").as_deref()),
                        notes(a.get::<Option<String>, _>("notes").as_deref()),
                    ]
                })
                .collect(),
            summary: vec![],
        });
    }

    let nominations = sqlx::query(
        r#"select c.name as course_name, n.priority, n.desired_period, n.status, n.notes,
                  r.starts_on::text as run_starts
           from masterdata.course_nomination n
           join masterdata.course c on c.id = n.course_id
           left join masterdata.course_run r on r.id = n.run_id
           where n.person_id::text = $1
           order by n.created_at desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if !nominations.is_empty() {
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Vormerkungen für Lehrgänge", "Course nominations")),
            columns: vec![
                ctx.t("Lehrgang", "Course"),
                ctx.t("Priorität", "Priority"),
                ctx.t("Gewünschter Zeitraum", "Desired period"),
                ctx.t("Termin", "Date"),
                ctx.t("Stand", "Status"),
                ctx.t("Bemerkung", "Remark"),
            ],
            rows: nominations
                .iter()
                .map(|n| {
                    let name: Value = n.get("course_name");
                    let course = name.get(ctx.language.as_str()).or_else(|| name.get("de")).and_then(|v| v.as_str()).unwrap_or("?");
                    vec![
                        course.to_string(),
                        n.get::<i32, _>("priority").to_string(),
                        ctx.value(n.get::<Option<String>, _>("desired_period").as_deref()),
                        ctx.date(n.get::<Option<String>, _>("run_starts").as_deref()),
                        nomination_status(&ctx, &n.get::<String, _>("status")),
                        notes(n.get::<Option<String>, _>("notes").as_deref()),
                    ]
                })
                .collect(),
            summary: vec![],
        });
    }

    let honors = sqlx::query(
        r#"select honor, awarded_on::text as awarded_on, notes from masterdata.honor_award
           where person_id::text = $1 order by awarded_on desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if !honors.is_empty() {
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Ehrungen", "Honours")),
            columns: vec![ctx.t("Ehrung", "Honour"), ctx.t("Verliehen am", "Awarded on"), ctx.t("Bemerkung", "Remark")],
            rows: honors
                .iter()
                .map(|h| {
                    vec![
                        catalog_name(&catalog, "honor", h.get::<Option<String>, _>("honor").as_deref()),
                        ctx.date(h.get::<Option<String>, _>("awarded_on").as_deref()),
                        notes(h.get::<Option<String>, _>("notes").as_deref()),
                    ]
                })
                .collect(),
            summary: vec![],
        });
    }

    let offices = sqlx::query(
        r#"select office, department_id::text as department_id, "from"::text as from_day, "to"::text as to_day, notes
           from masterdata.office_assignment where person_id::text = $1 order by "from" desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if !offices.is_empty() {
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Ämter", "Offices")),
            columns: vec![
                ctx.t("Amt", "Office"),
                ctx.t("Bereich", "Area"),
                ctx.t("Von", "From"),
                ctx.t("Bis", "Until"),
                ctx.t("Bemerkung", "Remark"),
            ],
            rows: offices
                .iter()
                .map(|o| {
                    let dept = o.get::<Option<String>, _>("department_id");
                    let area = match dept {
                        Some(id) => departments.get(&id).cloned().unwrap_or_else(|| ctx.t("eine frühere Abteilung", "a former department")),
                        None => ctx.t("Gesamtwehr", "whole brigade"),
                    };
                    vec![
                        catalog_name(&catalog, "office", o.get::<Option<String>, _>("office").as_deref()),
                        area,
                        ctx.date(o.get::<Option<String>, _>("from_day").as_deref()),
                        ctx.date(o.get::<Option<String>, _>("to_day").as_deref()),
                        notes(o.get::<Option<String>, _>("notes").as_deref()),
                    ]
                })
                .collect(),
            summary: vec![],
        });
    }

    let rests = sqlx::query(
        r#"select reason, "from"::text as from_day, "to"::text as to_day, notes
           from masterdata.rest_period where person_id::text = $1 order by "from" desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if !rests.is_empty() {
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Ruhezeiten", "Rest periods")),
            columns: vec![
                ctx.t("Grund", "Reason"),
                ctx.t("Von", "From"),
                ctx.t("Bis", "Until"),
                ctx.t("Bemerkung", "Remark"),
            ],
            rows: rests
                .iter()
                .map(|r| {
                    vec![
                        rest_reason(&ctx, &r.get::<String, _>("reason")),
                        ctx.date(r.get::<Option<String>, _>("from_day").as_deref()),
                        ctx.date(r.get::<Option<String>, _>("to_day").as_deref()),
                        notes(r.get::<Option<String>, _>("notes").as_deref()),
                    ]
                })
                .collect(),
            summary: vec![],
        });
    }

    let mut sections = vec![PersonDataSection {
        key: "masterdata".into(),
        title: ctx.t("Stammdaten", "Master data"),
        activity: "masterdata.persons".into(),
        categories: vec![
            ctx.t("Stammdaten", "Basic data"),
            ctx.t("Kontaktdaten", "Contact details"),
            ctx.t("Bankverbindung oder Geschäftspartnerkonto und Arbeitgeber", "Bank account or business partner account and employer"),
            ctx.t("Mitgliedschaft und Laufbahn", "Membership and career"),
            ctx.t("Qualifikationen und Lehrgänge", "Qualifications and courses"),
            ctx.t("Ehrungen und Ämter", "Honours and offices"),
            ctx.t("Bemerkungen", "Remarks"),
        ],
        health: false,
        blocks,
        records: vec![PersonDataRecords {
            entity: "masterdata.person".into(),
            ids: vec![person_id.clone()],
            label: Some(ctx.t("Personalakte", "Personnel file")),
        }],
        labels: vec![
            ("masterdata.membership".into(), ctx.t("Mitgliedschaft", "Membership")),
            ("masterdata.person_qualification".into(), ctx.t("Qualifikation", "Qualification")),
            ("masterdata.rank_assignment".into(), ctx.t("Dienstgrad", "Rank")),
            ("masterdata.honor_award".into(), ctx.t("Ehrung", "Honour")),
            ("masterdata.office_assignment".into(), ctx.t("Amt", "Office")),
            ("masterdata.rest_period".into(), ctx.t("Ruhezeit", "Rest period")),
            ("masterdata.course_attendance".into(), ctx.t("Lehrgangsteilnahme", "Course attendance")),
            ("masterdata.course_nomination".into(), ctx.t("Vormerkung für einen Lehrgang", "Course nomination")),
        ],
    }];

    // Driving licence
    let license: Value = person.get("driver_license");
    let checks = sqlx::query(
        r#"select checked_on::text as checked_on, method, device, checked_by_id::text as checked_by_id,
                  original_presented, classes, note, self_declaration, cancelled_at, cancel_reason
           from masterdata.driver_license_check where person_id::text = $1
           order by checked_on desc, recorded_at desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    let requests = sqlx::query(
        r#"select requested_at, reason, due_on::text as due_on, completed_by_check_id, withdrawn_at, withdraw_reason
           from masterdata.driver_license_request where person_id::text = $1 order by requested_at desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    let tokens = sqlx::query(
        r#"select kind, suffix, registered_at, revoked_at, revoke_reason
           from masterdata.driver_license_token where person_id::text = $1 order by registered_at desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    let classes_list = license.get("classes").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let has_license = !classes_list.is_empty()
        || license.get("documentExpiresOn").and_then(|v| v.as_str()).is_some()
        || license.get("legacyCheckedOn").and_then(|v| v.as_str()).is_some()
        || !checks.is_empty()
        || !requests.is_empty()
        || !tokens.is_empty();
    if has_license {
        let class_text = |list: &[Value]| -> String {
            let parts: Vec<String> = list
                .iter()
                .filter_map(|c| {
                    let class = c.get("class")?.as_str()?;
                    match c.get("expiresOn").and_then(|v| v.as_str()) {
                        Some(exp) => Some(ctx.t(&format!("{class} (bis {})", ctx.date(Some(exp))), &format!("{class} (until {})", ctx.date(Some(exp))))),
                        None => Some(class.to_string()),
                    }
                })
                .collect();
            if parts.is_empty() {
                "–".into()
            } else {
                parts.join(", ")
            }
        };
        let mut license_blocks = vec![PersonDataBlock::Fields {
            title: None,
            rows: vec![
                (ctx.t("Klassen", "Classes"), class_text(&classes_list)),
                (ctx.t("Dokument gültig bis", "Document valid until"), ctx.date(license.get("documentExpiresOn").and_then(|v| v.as_str()))),
                (
                    ctx.t("Letzte Kontrolle", "Last check"),
                    ctx.date(
                        license
                            .get("lastCheckedOn")
                            .and_then(|v| v.as_str())
                            .or_else(|| license.get("legacyCheckedOn").and_then(|v| v.as_str())),
                    ),
                ),
            ],
        }];
        if !checks.is_empty() {
            let mut rows = Vec::new();
            for c in &checks {
                let checked_by = ctx.person(c.get::<Option<String>, _>("checked_by_id").as_deref()).await;
                let method = method_label(&ctx, &c.get::<String, _>("method"));
                let device = c.get::<Option<String>, _>("device");
                let kind = match device {
                    Some(d) if !d.is_empty() => format!("{method}, {}", ctx.t(&format!("am Gerät „{d}“"), &format!("at device \"{d}\""))),
                    _ => method,
                };
                let classes: Value = c.get("classes");
                let class_arr = classes.as_array().cloned().unwrap_or_default();
                let mut note_parts = Vec::new();
                if let Some(n) = c.get::<Option<String>, _>("note").filter(|s| !s.is_empty()) {
                    note_parts.push(n);
                }
                if c.get::<Option<String>, _>("self_declaration").is_some_and(|t| !t.is_empty()) {
                    note_parts.push(ctx.t("Selbsterklärung bestätigt", "self-declaration confirmed"));
                }
                if let Some(cancelled) = c.get::<Option<chrono::DateTime<chrono::Utc>>, _>("cancelled_at") {
                    let reason = c.get::<Option<String>, _>("cancel_reason").unwrap_or_default();
                    note_parts.push(ctx.t(
                        &format!("storniert am {}{}", ctx.date_of(cancelled), if reason.is_empty() { String::new() } else { format!(": {reason}") }),
                        &format!("cancelled on {}{}", ctx.date_of(cancelled), if reason.is_empty() { String::new() } else { format!(": {reason}") }),
                    ));
                }
                rows.push(vec![
                    ctx.date(c.get::<Option<String>, _>("checked_on").as_deref()),
                    kind,
                    checked_by,
                    ctx.yes_no(Some(c.get("original_presented"))),
                    class_text(&class_arr),
                    if note_parts.is_empty() { "–".into() } else { note_parts.join("; ") },
                ]);
            }
            license_blocks.push(PersonDataBlock::Table {
                title: Some(ctx.t("Kontrollen", "Checks")),
                columns: vec![
                    ctx.t("Datum", "Date"),
                    ctx.t("Art", "Kind"),
                    ctx.t("Geprüft von", "Checked by"),
                    ctx.t("Original vorgelegt", "Original presented"),
                    ctx.t("Klassen", "Classes"),
                    ctx.t("Bemerkung", "Remark"),
                ],
                rows,
                summary: vec![],
            });
        }
        if !requests.is_empty() {
            license_blocks.push(PersonDataBlock::Table {
                title: Some(ctx.t("Aufforderungen zur erneuten Vorlage", "Requests to present it again")),
                columns: vec![
                    ctx.t("Angefordert am", "Requested on"),
                    ctx.t("Grund", "Reason"),
                    ctx.t("Fällig", "Due"),
                    ctx.t("Stand", "Status"),
                ],
                rows: requests
                    .iter()
                    .map(|r| {
                        let status = if r.get::<Option<String>, _>("completed_by_check_id").is_some() {
                            ctx.t("erledigt durch eine Kontrolle", "settled by a check")
                        } else if let Some(w) = r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("withdrawn_at") {
                            let reason = r.get::<Option<String>, _>("withdraw_reason").unwrap_or_default();
                            ctx.t(
                                &format!("zurückgenommen am {}{}", ctx.date_of(w), if reason.is_empty() { String::new() } else { format!(": {reason}") }),
                                &format!("withdrawn on {}{}", ctx.date_of(w), if reason.is_empty() { String::new() } else { format!(": {reason}") }),
                            )
                        } else {
                            ctx.t("offen", "open")
                        };
                        vec![
                            ctx.date_time_of(r.get("requested_at")),
                            r.get("reason"),
                            ctx.date(r.get::<Option<String>, _>("due_on").as_deref()),
                            status,
                        ]
                    })
                    .collect(),
                summary: vec![],
            });
        }
        if !tokens.is_empty() {
            license_blocks.push(PersonDataBlock::Table {
                title: Some(ctx.t("Transponder und Barcodes am Führerschein", "Stickers on the driving licence")),
                columns: vec![
                    ctx.t("Art", "Kind"),
                    ctx.t("Kennung endet auf", "ID ending in"),
                    ctx.t("Registriert am", "Registered on"),
                    ctx.t("Gesperrt", "Revoked"),
                ],
                rows: tokens
                    .iter()
                    .map(|t| {
                        let kind = if t.get::<String, _>("kind") == "nfc" {
                            ctx.t("NFC-Transponder", "NFC sticker")
                        } else {
                            ctx.t("Barcode", "barcode")
                        };
                        let revoked = match t.get::<Option<chrono::DateTime<chrono::Utc>>, _>("revoked_at") {
                            Some(at) => {
                                let reason = t.get::<Option<String>, _>("revoke_reason").unwrap_or_default();
                                format!("{}{}", ctx.date_of(at), if reason.is_empty() { String::new() } else { format!(": {reason}") })
                            }
                            None => ctx.t("nein", "no"),
                        };
                        vec![kind, t.get("suffix"), ctx.date_time_of(t.get("registered_at")), revoked]
                    })
                    .collect(),
                summary: vec![],
            });
        }
        sections.push(PersonDataSection {
            key: "masterdata.driver-license".into(),
            title: ctx.t("Führerschein", "Driving licence"),
            activity: "masterdata.driver-licenses".into(),
            categories: vec![ctx.t("Führerscheinklassen und Kontrollen", "Driving licence classes and checks")],
            health: false,
            blocks: license_blocks,
            records: vec![],
            labels: vec![],
        });
    }

    let devices = sqlx::query(
        r#"select kind, suffix, registered_at, revoked_at, revoke_reason
           from masterdata.person_device_token where person_id::text = $1 order by registered_at desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if !devices.is_empty() {
        sections.push(PersonDataSection {
            key: "masterdata.person-devices".into(),
            title: ctx.t("Geräte für den Infoterminal", "Devices for the info terminal"),
            activity: "masterdata.persons".into(),
            categories: vec![ctx.t("Gerätecodes der Person", "Device codes of the person")],
            health: false,
            blocks: vec![PersonDataBlock::Table {
                title: Some(ctx.t("Transponder und Barcodes der Person", "Stickers and barcodes of the person")),
                columns: vec![
                    ctx.t("Art", "Kind"),
                    ctx.t("Kennung endet auf", "ID ending in"),
                    ctx.t("Registriert am", "Registered on"),
                    ctx.t("Gesperrt", "Revoked"),
                ],
                rows: devices
                    .iter()
                    .map(|t| {
                        let kind = if t.get::<String, _>("kind") == "nfc" {
                            ctx.t("NFC-Transponder", "NFC sticker")
                        } else {
                            ctx.t("Barcode", "barcode")
                        };
                        let revoked = match t.get::<Option<chrono::DateTime<chrono::Utc>>, _>("revoked_at") {
                            Some(at) => {
                                let reason = t.get::<Option<String>, _>("revoke_reason").unwrap_or_default();
                                format!("{}{}", ctx.date_of(at), if reason.is_empty() { String::new() } else { format!(": {reason}") })
                            }
                            None => ctx.t("nein", "no"),
                        };
                        vec![kind, t.get("suffix"), ctx.date_time_of(t.get("registered_at")), revoked]
                    })
                    .collect(),
                summary: vec![],
            }],
            records: vec![],
            labels: vec![],
        });
    }

    Ok(sections)
}

async fn erasure(pool: PgPool, person_id: String, ctx: ErasureContext) -> Result<Vec<ErasureAreaInput>, sqlx::Error> {
    let person = sqlx::query(
        r#"select status, left_on::text as left_on, street, postal_code, city, phone_private, phone_mobile, phone_work,
                  email, birth_place, notes, nickname, birth_date, employer, bank, file_anonymized_at, anonymized_at,
                  driver_license
           from masterdata.person where id::text = $1"#,
    )
    .bind(&person_id)
    .fetch_optional(&pool)
    .await?;
    let Some(person) = person else {
        return Ok(vec![]);
    };
    let left_on = if person.get::<String, _>("status") == "left" {
        person.get::<Option<String>, _>("left_on")
    } else {
        None
    };
    let mut areas = Vec::new();
    let contact = [
        person.get::<Option<String>, _>("street"),
        person.get::<Option<String>, _>("postal_code"),
        person.get::<Option<String>, _>("city"),
        person.get::<Option<String>, _>("phone_private"),
        person.get::<Option<String>, _>("phone_mobile"),
        person.get::<Option<String>, _>("phone_work"),
        person.get::<Option<String>, _>("email"),
        person.get::<Option<String>, _>("birth_place"),
        person.get::<Option<String>, _>("notes"),
        person.get::<Option<String>, _>("nickname"),
    ]
    .iter()
    .any(|v| v.as_ref().is_some_and(|s| !s.is_empty()))
        || person.get::<Option<chrono::NaiveDate>, _>("birth_date").is_some()
        || person.get::<Option<Value>, _>("employer").is_some()
        || person.get::<Option<Value>, _>("bank").is_some();
    if contact {
        let hold = if left_on.is_some() {
            None
        } else {
            ctx.retain("masterdata.person-file", None)
        };
        areas.push(ErasureAreaInput {
            key: "masterdata.contact".into(),
            title: LocalizedText::new("Stammdaten", "Master data"),
            data: LocalizedText::new(
                "Kontakt, Geburtsdatum, Bankverbindung, Arbeitgeber, Bemerkungen",
                "Contact, date of birth, bank account, employer, remarks",
            ),
            count: 1,
            outcome: if hold.is_some() { ErasureOutcome::Keep } else { ErasureOutcome::Delete },
            keep_until: hold.as_ref().and_then(|h| h.until.clone()),
            reason: hold.map(|h| h.reason),
            identity: false,
        });
    }
    if person.get::<Option<chrono::DateTime<chrono::Utc>>, _>("file_anonymized_at").is_none() {
        let quals: i64 = sqlx::query_scalar("select count(*) from masterdata.person_qualification where person_id::text = $1")
            .bind(&person_id)
            .fetch_one(&pool)
            .await?;
        let courses: i64 = sqlx::query_scalar("select count(*) from masterdata.course_attendance where person_id::text = $1")
            .bind(&person_id)
            .fetch_one(&pool)
            .await?;
        let nominations: i64 = sqlx::query_scalar("select count(*) from masterdata.course_nomination where person_id::text = $1")
            .bind(&person_id)
            .fetch_one(&pool)
            .await?;
        let honors: i64 = sqlx::query_scalar("select count(*) from masterdata.honor_award where person_id::text = $1")
            .bind(&person_id)
            .fetch_one(&pool)
            .await?;
        let offices: i64 = sqlx::query_scalar("select count(*) from masterdata.office_assignment where person_id::text = $1")
            .bind(&person_id)
            .fetch_one(&pool)
            .await?;
        let rests: i64 = sqlx::query_scalar("select count(*) from masterdata.rest_period where person_id::text = $1")
            .bind(&person_id)
            .fetch_one(&pool)
            .await?;
        let checks: i64 = sqlx::query_scalar("select count(*) from masterdata.driver_license_check where person_id::text = $1")
            .bind(&person_id)
            .fetch_one(&pool)
            .await?;
        let requests: i64 = sqlx::query_scalar("select count(*) from masterdata.driver_license_request where person_id::text = $1")
            .bind(&person_id)
            .fetch_one(&pool)
            .await?;
        let tokens: i64 = sqlx::query_scalar("select count(*) from masterdata.driver_license_token where person_id::text = $1")
            .bind(&person_id)
            .fetch_one(&pool)
            .await?;
        let devices: i64 = sqlx::query_scalar("select count(*) from masterdata.person_device_token where person_id::text = $1")
            .bind(&person_id)
            .fetch_one(&pool)
            .await?;
        let license_val: Value = person.get("driver_license");
        let license_classes = license_val.get("classes").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
        let license = if license_classes > 0 || checks > 0 || requests > 0 || tokens > 0 { 1 } else { 0 };
        let total = quals + courses + nominations + honors + offices + rests + checks + requests + tokens + devices + license;
        if total > 0 {
            let parts = vec![
                count_label(quals, ("Qualifikation", "Qualifikationen"), ("qualification", "qualifications")),
                count_label(courses + nominations, ("Lehrgang", "Lehrgänge"), ("course", "courses")),
                count_label(honors, ("Ehrung", "Ehrungen"), ("honour", "honours")),
                count_label(offices, ("Amt", "Ämter"), ("office", "offices")),
                count_label(rests, ("Ruhezeit", "Ruhezeiten"), ("rest period", "rest periods")),
                if license > 0 {
                    Some(LocalizedText::new(
                        format!("Führerschein ({checks} {})", if checks == 1 { "Kontrolle" } else { "Kontrollen" }),
                        format!("Driving licence ({checks} {})", if checks == 1 { "check" } else { "checks" }),
                    ))
                } else {
                    None
                },
            ];
            let hold = ctx.retain("masterdata.person-file", left_on.as_deref());
            areas.push(ErasureAreaInput {
                key: "masterdata.person-file".into(),
                title: LocalizedText::new("Personalakte", "Personnel file"),
                data: join_parts(parts),
                count: total,
                outcome: if hold.is_some() { ErasureOutcome::Keep } else { ErasureOutcome::Delete },
                keep_until: hold.as_ref().and_then(|h| h.until.clone()),
                reason: hold.map(|h| h.reason),
                identity: false,
            });
        }
    }
    if person.get::<Option<chrono::DateTime<chrono::Utc>>, _>("anonymized_at").is_none() {
        let memberships: i64 = sqlx::query_scalar("select count(*) from masterdata.membership where person_id::text = $1")
            .bind(&person_id)
            .fetch_one(&pool)
            .await?;
        let ranks: i64 = sqlx::query_scalar("select count(*) from masterdata.rank_assignment where person_id::text = $1")
            .bind(&person_id)
            .fetch_one(&pool)
            .await?;
        let hold = ctx.retain("masterdata.person-core", left_on.as_deref());
        let reason = hold.as_ref().map(|h| h.reason.clone()).unwrap_or_else(|| {
            LocalizedText::new(
                "Name „N. N.“; Mitgliedschaften und Dienstgrade bleiben für die Statistik",
                "Name \"N. N.\"; memberships and ranks stay for the statistics",
            )
        });
        areas.push(ErasureAreaInput {
            key: "masterdata.person-core".into(),
            title: LocalizedText::new("Grunddaten", "Basic data"),
            data: join_parts(vec![
                Some(LocalizedText::new("Name, Personalnummer", "Name, personnel number")),
                count_label(memberships, ("Mitgliedschaft", "Mitgliedschaften"), ("membership", "memberships")),
                count_label(ranks, ("Dienstgrad", "Dienstgrade"), ("rank", "ranks")),
            ]),
            count: 1 + memberships + ranks,
            outcome: if hold.is_some() { ErasureOutcome::Keep } else { ErasureOutcome::Anonymize },
            keep_until: hold.and_then(|h| h.until),
            reason: Some(reason),
            identity: true,
        });
    }
    Ok(areas)
}

async fn clear_contact(pool: &PgPool, person_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"update masterdata.person set
             salutation = '', title = '', nickname = '', street = '', postal_code = '', city = '',
             phone_private = '', phone_mobile = '', phone_work = '', email = '', birth_date = null,
             birth_place = '', employer = null, bank = null, notes = ''
           where id::text = $1"#,
    )
    .bind(person_id)
    .execute(pool)
    .await?;
    // Drop contact fields from person history entries.
    let entries = sqlx::query("select id, changes from core.history where entity = 'masterdata.person' and entity_id = $1")
        .bind(person_id)
        .fetch_all(pool)
        .await?;
    let camel_fields = [
        "salutation", "title", "nickname", "street", "postalCode", "city", "phonePrivate", "phoneMobile",
        "phoneWork", "email", "birthDate", "birthPlace", "employer", "bank", "notes",
    ];
    for entry in entries {
        let id: uuid::Uuid = entry.get("id");
        let changes: Value = entry.get("changes");
        let Some(obj) = changes.as_object() else { continue };
        let filtered: serde_json::Map<String, Value> = obj
            .iter()
            .filter(|(k, _)| !camel_fields.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if filtered.is_empty() {
            sqlx::query("delete from core.history where id = $1").bind(id).execute(pool).await?;
        } else {
            sqlx::query("update core.history set changes = $2 where id = $1")
                .bind(id)
                .bind(Value::Object(filtered))
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}

async fn clear_file(pool: &PgPool, person_id: &str) -> Result<(), sqlx::Error> {
    clear_contact(pool, person_id).await?;
    sqlx::query(
        r#"update masterdata.person set driver_license = $2::jsonb, file_anonymized_at = now() where id::text = $1"#,
    )
    .bind(person_id)
    .bind(EMPTY_DRIVER_LICENSE)
    .execute(pool)
    .await?;
    sqlx::query("delete from masterdata.person_qualification where person_id::text = $1")
        .bind(person_id)
        .execute(pool)
        .await?;
    sqlx::query("delete from masterdata.honor_award where person_id::text = $1")
        .bind(person_id)
        .execute(pool)
        .await?;
    sqlx::query("delete from masterdata.office_assignment where person_id::text = $1")
        .bind(person_id)
        .execute(pool)
        .await?;
    sqlx::query("delete from masterdata.rest_period where person_id::text = $1")
        .bind(person_id)
        .execute(pool)
        .await?;
    sqlx::query("delete from masterdata.course_attendance where person_id::text = $1")
        .bind(person_id)
        .execute(pool)
        .await?;
    sqlx::query("delete from masterdata.course_nomination where person_id::text = $1")
        .bind(person_id)
        .execute(pool)
        .await?;
    sqlx::query("delete from masterdata.driver_license_check where person_id::text = $1")
        .bind(person_id)
        .execute(pool)
        .await?;
    sqlx::query("delete from masterdata.driver_license_request where person_id::text = $1")
        .bind(person_id)
        .execute(pool)
        .await?;
    sqlx::query("delete from masterdata.driver_license_token where person_id::text = $1")
        .bind(person_id)
        .execute(pool)
        .await?;
    sqlx::query("delete from masterdata.person_device_token where person_id::text = $1")
        .bind(person_id)
        .execute(pool)
        .await?;
    sqlx::query(
        r#"delete from core.history
           where (entity = 'masterdata.person' and entity_id = $1)
              or (parent_entity = 'masterdata.person' and parent_id = $1)"#,
    )
    .bind(person_id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn anonymize_names(pool: &PgPool, person_ids: &[String]) -> Result<(), sqlx::Error> {
    // Nest uses firstName/lastName "N." so the display reads "N. N.".
    sqlx::query(
        r#"update masterdata.person
           set personnel_number = null, first_name = 'N.', last_name = 'N.', anonymized_at = now()
           where id::text = any($1) and anonymized_at is null"#,
    )
    .bind(person_ids)
    .execute(pool)
    .await?;
    sqlx::query(
        r#"delete from core.history
           where (entity = 'masterdata.person' and entity_id = any($1))
              or (parent_entity = 'masterdata.person' and parent_id = any($1))"#,
    )
    .bind(person_ids)
    .execute(pool)
    .await?;
    Ok(())
}

async fn erase(pool: PgPool, person_id: String, areas: Vec<ErasureArea>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    let keys: std::collections::HashSet<_> = areas.iter().map(|a| a.key.as_str()).collect();
    if keys.contains("masterdata.contact") {
        clear_contact(&pool, &person_id).await?;
    }
    if keys.contains("masterdata.person-file") {
        clear_file(&pool, &person_id).await?;
    }
    if keys.contains("masterdata.person-core") {
        anonymize_names(&pool, &[person_id]).await?;
    }
    Ok(())
}

async fn anonymize(pool: PgPool, person_ids: Vec<String>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    for id in &person_ids {
        clear_file(&pool, id).await?;
    }
    anonymize_names(&pool, &person_ids).await?;
    Ok(())
}

/// Registers the masterdata person-data handler.
pub fn register_person_data() {
    person_data::register("masterdata")
        .describe(describe_person)
        .erasure(erasure)
        .erase(erase)
        .anonymize(anonymize)
        .finish();
}
