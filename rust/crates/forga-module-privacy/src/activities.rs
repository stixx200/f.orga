//! Processing activities from Nest `CORE_ACTIVITIES` + module manifests (`privacy.activities`).
//! Inactive modules are filtered via `core.module` at runtime.

use serde_json::{json, Value};

#[derive(Clone, Copy)]
pub(crate) struct Loc {
    pub de: &'static str,
    pub en: &'static str,
}

impl Loc {
    pub fn json(self) -> Value { json!({ "de": self.de, "en": self.en }) }
}

#[derive(Clone, Copy)]
pub(crate) struct KnownActivity {
    pub key: &'static str,
    pub module_id: &'static str,
    pub module_name: Loc,
    pub name: Loc,
    pub purpose: Loc,
    pub subjects: &'static [Loc],
    pub categories: &'static [Loc],
    pub recipients: &'static [Loc],
    pub retention_keys: &'static [&'static str],
    pub health: bool,
    pub health_note: Option<Loc>,
    pub legal_basis_hint: Option<Loc>,
    pub third_parties: bool,
}

pub(crate) const KNOWN_ACTIVITIES: &[KnownActivity] = &[
    KnownActivity {
        key: "clothing.issues",
        module_id: "clothing",
        module_name: Loc { de: "Kleiderkammer", en: "Clothing store" },
        name: Loc { de: "Kleiderkammer", en: "Clothing store" },
        purpose: Loc { de: "Ausgabe, Rücknahme und Pflege der persönlichen Schutzausrüstung", en: "Issue, return and care of personal protective equipment" },
        subjects: &[
        Loc { de: "Angehörige der Feuerwehr", en: "Members of the fire brigade" },
    ],
        categories: &[
        Loc { de: "Größen, ausgegebene und zurückgenommene Stücke", en: "Sizes, items issued and returned" },
    ],
        recipients: &[],
        retention_keys: &[],
        health: false,
        health_note: None,
        legal_basis_hint: Some(Loc { de: "Ausstattung der Feuerwehr (FwG), Arbeitsschutz; mit dem DSB festlegen", en: "Equipment of the fire brigade (FwG), occupational safety; decide with the DPO" }),
        third_parties: false,
    },
    KnownActivity {
        key: "compensation.payouts",
        module_id: "compensation",
        module_name: Loc { de: "Entschädigungen", en: "Compensation" },
        name: Loc { de: "Entschädigung", en: "Compensation" },
        purpose: Loc { de: "Berechnung und Auszahlung der Entschädigung nach der Entschädigungssatzung", en: "Calculating and paying compensation under the compensation statute" },
        subjects: &[
        Loc { de: "Angehörige der Feuerwehr", en: "Members of the fire brigade" },
        Loc { de: "Arbeitgeber (Verdienstausfall)", en: "Employers (loss of earnings)" },
    ],
        categories: &[
        Loc { de: "Posten mit Anlass, Stunden und Betrag, Auszahlungsläufe, Bankverbindung", en: "Items with occasion, hours and amount, payout runs, bank account" },
    ],
        recipients: &[
        Loc { de: "Gemeindeverwaltung/Kämmerei (Auszahlung)", en: "Municipal administration/treasury (payout)" },
    ],
        retention_keys: &["compensation.runs"],
        health: false,
        health_note: None,
        legal_basis_hint: Some(Loc { de: "Entschädigungsregelung des FwG und Entschädigungssatzung; Aufbewahrung als Kassenunterlage", en: "Compensation rules of the FwG and compensation statute; kept as accounting record" }),
        third_parties: false,
    },
    KnownActivity {
        key: "cost-recovery.notices",
        module_id: "cost-recovery",
        module_name: Loc { de: "Kostenersatz", en: "Cost recovery" },
        name: Loc { de: "Kostenersatz", en: "Cost recovery" },
        purpose: Loc { de: "Erhebung des Kostenersatzes für Einsätze nach der Kostenersatzsatzung", en: "Recovering the costs of operations under the cost recovery statute" },
        subjects: &[
        Loc { de: "Kostenschuldner (Verursacher, Eigentümer, Halter)", en: "Debtors (causers, owners, keepers)" },
    ],
        categories: &[
        Loc { de: "Name, Anschrift, Einsatz, Personal- und Fahrzeugansätze, Zahlungen und Mahnungen", en: "Name, address, incident, personnel and vehicle rates, payments and reminders" },
    ],
        recipients: &[
        Loc { de: "Gemeindeverwaltung/Kämmerei (Sollstellung, Zahlungseingang)", en: "Municipal administration/treasury (debit entry, payments)" },
    ],
        retention_keys: &["cost-recovery.notices"],
        health: false,
        health_note: None,
        legal_basis_hint: Some(Loc { de: "Kostenersatz nach dem FwG und der Kostenersatzsatzung; mit dem DSB festlegen", en: "Cost recovery under the FwG and the cost recovery statute; decide with the DPO" }),
        third_parties: true,
    },
    KnownActivity {
        key: "duty-officer.roster",
        module_id: "duty-officer",
        module_name: Loc { de: "Einsatzleiter vom Dienst", en: "Duty officer" },
        name: Loc { de: "Einsatzleiter vom Dienst", en: "Duty officer" },
        purpose: Loc { de: "Dienstplan der Sonderdienste (z. B. Einsatzleiter vom Dienst) und ihre Entschädigung", en: "Roster of special duties (e.g. duty officer) and their compensation" },
        subjects: &[
        Loc { de: "Einsatzleiter vom Dienst", en: "Duty officers" },
    ],
        categories: &[
        Loc { de: "Dienste mit Zeitraum, Entschädigung, Notizen", en: "Duties with period, compensation, notes" },
    ],
        recipients: &[
        Loc { de: "Gemeindeverwaltung/Kämmerei (Entschädigung)", en: "Municipal administration/treasury (compensation)" },
    ],
        retention_keys: &[],
        health: false,
        health_note: None,
        legal_basis_hint: Some(Loc { de: "Feuerwehrgesetz Baden-Württemberg (FwG), Entschädigungssatzung; mit dem DSB festlegen", en: "Fire Brigade Act of Baden-Württemberg (FwG), compensation statute; decide with the DPO" }),
        third_parties: false,
    },
    KnownActivity {
        key: "equipment.inspections",
        module_id: "equipment",
        module_name: Loc { de: "Geräte", en: "Equipment" },
        name: Loc { de: "Geräteprüfung", en: "Equipment inspection" },
        purpose: Loc { de: "Prüfung und Instandhaltung der Geräte, Nachweis der Prüfungen und gemeldeten Mängel", en: "Inspection and maintenance of equipment, evidence of inspections and reported defects" },
        subjects: &[
        Loc { de: "Prüfer und Meldende von Mängeln", en: "Inspectors and persons reporting defects" },
    ],
        categories: &[
        Loc { de: "Name des Prüfers, Prüfungen mit Ergebnis, gemeldete Mängel", en: "Name of the inspector, inspections with result, reported defects" },
    ],
        recipients: &[],
        retention_keys: &["equipment.retired"],
        health: false,
        health_note: None,
        legal_basis_hint: Some(Loc { de: "Prüfpflichten (DGUV, Herstellerangaben); mit dem DSB festlegen", en: "Duties to inspect (DGUV, manufacturer); decide with the DPO" }),
        third_parties: false,
    },
    KnownActivity {
        key: "incidents.reports",
        module_id: "incidents",
        module_name: Loc { de: "Einsatzberichte", en: "Incident reports" },
        name: Loc { de: "Einsatzdokumentation", en: "Incident documentation" },
        purpose: Loc { de: "Dokumentation der Einsätze, Grundlage für Entschädigung, Kostenersatz und Jahresstatistik", en: "Documentation of incidents, basis for compensation, cost recovery and annual statistics" },
        subjects: &[
        Loc { de: "Einsatzkräfte", en: "Fire fighters on duty" },
        Loc { de: "Beteiligte (Geschädigte, Verursacher, Zeugen, Anrufer)", en: "Persons involved (injured parties, causers, witnesses, callers)" },
    ],
        categories: &[
        Loc { de: "Einsatzzeiten, Funktion, Fahrzeug, Atemschutz", en: "Times of the operation, function, vehicle, breathing apparatus" },
        Loc { de: "Name, Anschrift, Telefon und Kennzeichen von Beteiligten", en: "Name, address, phone and licence plate of persons involved" },
        Loc { de: "Lage, Maßnahmen, Fotos", en: "Situation, measures, photos" },
    ],
        recipients: &[
        Loc { de: "Kreisbrandmeister und Statistikportal (Jahresstatistik, nur Zahlen ohne Namen)", en: "District fire officer and statistics portal (annual statistics, figures only, no names)" },
    ],
        retention_keys: &["incidents.incidents", "incidents.involved-parties"],
        health: true,
        health_note: Some(Loc { de: "Verletzungen von Einsatzkräften und Beteiligten", en: "Injuries of fire fighters and persons involved" }),
        legal_basis_hint: Some(Loc { de: "Feuerwehrgesetz Baden-Württemberg (FwG), Dokumentation der Einsätze; mit dem DSB festlegen", en: "Fire Brigade Act of Baden-Württemberg (FwG), documentation of operations; decide with the DPO" }),
        third_parties: true,
    },
    KnownActivity {
        key: "masterdata.persons",
        module_id: "masterdata",
        module_name: Loc { de: "Stammdaten", en: "Master data" },
        name: Loc { de: "Personalverwaltung", en: "Personnel administration" },
        purpose: Loc { de: "Führung der Personalakte der Feuerwehrangehörigen: Mitgliedschaft, Laufbahn, Ausbildung, Ehrungen und Erreichbarkeit", en: "Keeping the personnel file of the fire brigade members: membership, career, training, honours and contact" },
        subjects: &[
        Loc { de: "Angehörige der Feuerwehr (auch Jugendfeuerwehr und Altersabteilung)", en: "Members of the fire brigade (including youth and veterans department)" },
        Loc { de: "Arbeitgeber der Mitglieder", en: "Employers of the members" },
    ],
        categories: &[
        Loc { de: "Name, Geburtsdatum und -ort, Anschrift, Telefon, E-Mail", en: "Name, date and place of birth, address, phone, e-mail" },
        Loc { de: "Mitgliedschaft, Dienstgrade, Qualifikationen, Lehrgänge, Ehrungen, Ämter, Ruhezeiten", en: "Membership, ranks, qualifications, courses, honours, offices, rest periods" },
        Loc { de: "Arbeitgeber, Bankverbindung, Bemerkungen", en: "Employer, bank account, remarks" },
    ],
        recipients: &[
        Loc { de: "Gemeindeverwaltung (Ehrungen, Personalangelegenheiten)", en: "Municipal administration (honours, personnel matters)" },
    ],
        retention_keys: &["masterdata.person-core", "masterdata.person-file"],
        health: false,
        health_note: None,
        legal_basis_hint: Some(Loc { de: "Feuerwehrgesetz Baden-Württemberg (FwG) und Feuerwehrsatzung; mit dem DSB festlegen", en: "Fire Brigade Act of Baden-Württemberg (FwG) and fire brigade statute; decide with the DPO" }),
        third_parties: false,
    },
    KnownActivity {
        key: "masterdata.driver-licenses",
        module_id: "masterdata",
        module_name: Loc { de: "Stammdaten", en: "Master data" },
        name: Loc { de: "Führerscheinkontrolle", en: "Driving licence checks" },
        purpose: Loc { de: "Nachweis der Fahrberechtigung für Einsatzfahrzeuge (Halterpflicht der Gemeinde)", en: "Evidence of the driving permission for fire service vehicles (duty of the vehicle owner)" },
        subjects: &[
        Loc { de: "Fahrer von Einsatzfahrzeugen", en: "Drivers of fire service vehicles" },
    ],
        categories: &[
        Loc { de: "Führerscheinklassen mit Ablauf, Kontrollen mit Datum und Prüfer, Transponder", en: "Licence classes with expiry, checks with date and checker, transponders" },
    ],
        recipients: &[],
        retention_keys: &["masterdata.person-file"],
        health: false,
        health_note: None,
        legal_basis_hint: Some(Loc { de: "Halterpflichten (§ 21 StVG); mit dem DSB festlegen", en: "Duties of the vehicle owner (§ 21 StVG); decide with the DPO" }),
        third_parties: false,
    },
    KnownActivity {
        key: "mp-feuer.transfer",
        module_id: "mp-feuer",
        module_name: Loc { de: "MP-Feuer", en: "MP-Feuer" },
        name: Loc { de: "Datenübernahme aus MP-Feuer", en: "Data transfer from MP-Feuer" },
        purpose: Loc { de: "Übernahme der Daten aus der bisherigen Anwendung MP-Feuer und Nachweis der Übernahme", en: "Transfer of the data from the previous application MP-Feuer and evidence of the transfer" },
        subjects: &[
        Loc { de: "Angehörige der Feuerwehr (Daten aus MP-Feuer)", en: "Members of the fire brigade (data from MP-Feuer)" },
    ],
        categories: &[
        Loc { de: "Zeilen der Transferdateien bis zur Übernahme, Laufberichte", en: "Rows of the transfer files until the transfer, run reports" },
    ],
        recipients: &[],
        retention_keys: &["mp-feuer.run-reports"],
        health: false,
        health_note: None,
        legal_basis_hint: Some(Loc { de: "wie die übernommenen Daten (Personalverwaltung, Einsätze, Dienste)", en: "as the transferred data (personnel administration, incidents, sessions)" }),
        third_parties: false,
    },
    KnownActivity {
        key: "privacy.data-protection",
        module_id: "privacy",
        module_name: Loc { de: "Datenschutz", en: "Data protection" },
        name: Loc { de: "Datenschutzverwaltung", en: "Data protection administration" },
        purpose: Loc { de: "Bearbeitung von Betroffenenanfragen, Einwilligungen, Information nach Art. 13/14, Leseprotokoll und Dokumentation von Datenpannen (Rechenschaftspflicht)", en: "Handling data subject requests, consents, information under Art. 13/14, read log and documentation of data breaches (accountability)" },
        subjects: &[
        Loc { de: "Mitglieder und Benutzer von f.orga", en: "Members and users of f.orga" },
        Loc { de: "Dritte, die eine Anfrage stellen", en: "Third parties making a request" },
    ],
        categories: &[
        Loc { de: "Anfragen mit Inhalt, Frist und Antwort", en: "Requests with content, deadline and reply" },
        Loc { de: "Einwilligungen und Widerrufe, Kenntnisnahme des Datenschutzhinweises", en: "Consents and withdrawals, acknowledgement of the privacy notice" },
        Loc { de: "Einschränkung der Verarbeitung, Information nach Art. 13/14", en: "Restriction of processing, information under Art. 13/14" },
        Loc { de: "Leseprotokoll (wer hat wann besonders geschützte Daten gelesen)", en: "Read log (who read especially protected data when)" },
        Loc { de: "Datenpannen mit betroffenen Personen", en: "Data breaches with persons affected" },
    ],
        recipients: &[
        Loc { de: "Aufsichtsbehörde (Meldung einer Datenpanne)", en: "Supervisory authority (notification of a data breach)" },
    ],
        retention_keys: &["privacy.access-log", "privacy.access-reports", "privacy.breaches"],
        health: false,
        health_note: None,
        legal_basis_hint: Some(Loc { de: "Art. 12–22, 30, 33, 34 DSGVO; Rechenschaftspflicht (Art. 5 Abs. 2 DSGVO)", en: "Art. 12–22, 30, 33, 34 GDPR; accountability (Art. 5(2) GDPR)" }),
        third_parties: true,
    },
    KnownActivity {
        key: "promotions.promotions",
        module_id: "promotions",
        module_name: Loc { de: "Beförderungen", en: "Promotions" },
        name: Loc { de: "Beförderungen", en: "Promotions" },
        purpose: Loc { de: "Vorbereitung und Nachweis der Beförderungen nach den Beförderungsregeln", en: "Preparing and documenting promotions under the promotion rules" },
        subjects: &[
        Loc { de: "Angehörige der Feuerwehr", en: "Members of the fire brigade" },
    ],
        categories: &[
        Loc { de: "Dienstgrad, Dienstzeit, Lehrgänge, Ausschlüsse mit Grund, Entscheidungen", en: "Rank, years of service, courses, exclusions with reason, decisions" },
    ],
        recipients: &[],
        retention_keys: &[],
        health: false,
        health_note: None,
        legal_basis_hint: Some(Loc { de: "Feuerwehrgesetz Baden-Württemberg (FwG) und Regeln für Beförderungen; mit dem DSB festlegen", en: "Fire Brigade Act of Baden-Württemberg (FwG) and promotion rules; decide with the DPO" }),
        third_parties: false,
    },
    KnownActivity {
        key: "respiratory-protection.fitness",
        module_id: "respiratory-protection",
        module_name: Loc { de: "Atemschutz", en: "Respiratory protection" },
        name: Loc { de: "Atemschutzüberwachung", en: "Breathing apparatus monitoring" },
        purpose: Loc { de: "Überwachung der Atemschutztauglichkeit nach FwDV 7 (Untersuchungen, Übungen, Unterweisungen, Einsätze)", en: "Monitoring the fitness for breathing apparatus (examinations, exercises, briefings, operations)" },
        subjects: &[
        Loc { de: "Atemschutzgeräteträger", en: "Breathing apparatus wearers" },
    ],
        categories: &[
        Loc { de: "Eignungsuntersuchungen mit Ergebnis und Einschränkungen", en: "Medical examinations with result and restrictions" },
        Loc { de: "Übungen, Unterweisungen, Einsätze unter Atemschutz", en: "Exercises, briefings, operations with breathing apparatus" },
    ],
        recipients: &[
        Loc { de: "Ärztin/Arzt der Eignungsuntersuchung", en: "Physician of the medical examination" },
    ],
        retention_keys: &[],
        health: true,
        health_note: Some(Loc { de: "Ergebnis der Eignungsuntersuchung und Einschränkungen", en: "Result of the medical examination and restrictions" }),
        legal_basis_hint: Some(Loc { de: "FwDV 7, DGUV Vorschrift 49; Art. 9 Abs. 2 DSGVO mit dem DSB klären", en: "FwDV 7, DGUV regulation 49; clarify Art. 9(2) GDPR with the DPO" }),
        third_parties: false,
    },
    KnownActivity {
        key: "training.sessions",
        module_id: "training",
        module_name: Loc { de: "Dienste", en: "Services" },
        name: Loc { de: "Dienstbetrieb", en: "Service operations" },
        purpose: Loc { de: "Planung und Nachweis der Dienste und der Ausbildung, Dienstbeteiligung", en: "Planning and evidence of sessions and training, participation" },
        subjects: &[
        Loc { de: "Angehörige der Feuerwehr", en: "Members of the fire brigade" },
        Loc { de: "Ausbilder", en: "Instructors" },
    ],
        categories: &[
        Loc { de: "Anwesenheit mit Zeiten, Entschuldigungen mit Grund, Funktion, Atemschutz", en: "Attendance with times, excuses with reason, function, breathing apparatus" },
    ],
        recipients: &[],
        retention_keys: &["training.sessions"],
        health: true,
        health_note: Some(Loc { de: "Entschuldigung „krank“, Verletzungen im Dienst", en: "Excuse \"sick\", injuries on duty" }),
        legal_basis_hint: Some(Loc { de: "Feuerwehrgesetz Baden-Württemberg (FwG), Dienstpflicht und Ausbildung; mit dem DSB festlegen", en: "Fire Brigade Act of Baden-Württemberg (FwG), duty and training; decide with the DPO" }),
        third_parties: false,
    },
    KnownActivity {
        key: "core.accounts",
        module_id: "core",
        module_name: Loc { de: "Kern", en: "Core" },
        name: Loc { de: "Benutzerkonten und Protokolle", en: "User accounts and protocols" },
        purpose: Loc { de: "Zugang zu f.orga, Nachweis von Änderungen und Zugriffen (Datensicherheit)", en: "Access to f.orga, evidence of changes and access (data security)" },
        subjects: &[
        Loc { de: "Benutzer von f.orga", en: "Users of f.orga" },
    ],
        categories: &[
        Loc { de: "Benutzername, Name, E-Mail-Adresse, Rollen und Rechte", en: "Username, name, e-mail address, roles and permissions" },
        Loc { de: "Anmeldungen, Sitzungen, zweiter Faktor, API-Tokens", en: "Logins, sessions, second factor, API tokens" },
        Loc { de: "Audit-Log und Historie der Änderungen", en: "Audit log and history of changes" },
    ],
        recipients: &[],
        retention_keys: &["core.audit", "core.history", "core.locked-accounts"],
        health: false,
        health_note: None,
        legal_basis_hint: Some(Loc { de: "Datensicherheit (Art. 32 DSGVO), Rechenschaftspflicht (Art. 5 Abs. 2 DSGVO)", en: "Security of processing (Art. 32 GDPR), accountability (Art. 5(2) GDPR)" }),
        third_parties: false,
    },
];

impl KnownActivity {
    pub fn to_json(self) -> Value {
        json!({
            "key": self.key,
            "module": { "id": self.module_id, "name": self.module_name.json() },
            "name": self.name.json(),
            "purpose": self.purpose.json(),
            "subjects": self.subjects.iter().map(|l| l.json()).collect::<Vec<_>>(),
            "categories": self.categories.iter().map(|l| l.json()).collect::<Vec<_>>(),
            "health": self.health,
            "healthNote": self.health_note.map(|l| l.json()),
            "legalBasisHint": self.legal_basis_hint.map(|l| l.json()),
            "thirdParties": self.third_parties,
            "moduleRecipients": self.recipients.iter().map(|l| l.json()).collect::<Vec<_>>(),
            "retentionKeys": self.retention_keys,
        })
    }
}
