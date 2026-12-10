//! Localized names of Nest `ListRegistry` templates (for audit / breach-tools labels).
//! Kept as a static catalog so privacy can resolve `lists.exported` without a full list runtime.

/// `(de, en)` display name of a registered list template, if known.
pub fn list_display_name(list_id: &str) -> Option<(&'static str, &'static str)> {
    LIST_NAMES.iter().find(|(id, _)| *id == list_id).map(|(_, name)| *name)
}

const LIST_NAMES: &[(&str, (&str, &str))] = &[
    ("clothing.due", ("Fällige Wäsche und Prüfungen", "Washing and inspections due")),
    ("clothing.issued", ("Ausgegebene Schutzausrüstung", "Issued protective equipment")),
    ("compensation.statement", ("Abrechnungsübersicht", "Compensation statement")),
    ("compensation.year-totals", ("Jahressummen je Person", "Annual totals per person")),
    ("cost-recovery.fire-alarms", ("BMA-Fehlalarme je Objekt", "Fire alarm system false alarms per object")),
    ("cost-recovery.open", ("Offene Bescheide", "Open notices")),
    ("cost-recovery.without-notice", ("Zur Abrechnung freigegebene Einsätze ohne Bescheid", "Incidents released for billing without notice")),
    ("cost-recovery.year", ("Bescheide je Jahr", "Notices per year")),
    ("equipment.counts", ("Bestandszählung", "Stock count")),
    ("equipment.defects", ("Offene Mängel", "Open defects")),
    ("equipment.due", ("Fällige Prüfungen", "Inspections due")),
    ("equipment.inspection-report", ("Prüfprotokoll", "Inspection report")),
    ("equipment.inspection-sheet", ("Prüfablauf zum Ausfüllen", "Inspection procedure to fill in")),
    ("equipment.inspections", ("Prüfhistorie", "Inspection history")),
    ("equipment.inventory", ("Inventarliste", "Inventory")),
    ("equipment.loading", ("Beladeliste", "Loading list")),
    ("equipment.retired", ("Ausgesonderte Geräte", "Retired equipment")),
    ("equipment.stock", ("Bestand (Schläuche, Verbrauchsmaterial)", "Stock (hoses, consumables)")),
    ("incidents.hours-per-person", ("Einsatzstunden je Person", "Incident hours per person")),
    ("incidents.incidents", ("Einsätze", "Incidents")),
    ("incidents.open-reports", ("Offene Einsatzberichte", "Open incident reports")),
    ("incidents.per-department", ("Einsätze je Abteilung", "Incidents per department")),
    ("masterdata.age-limits", ("Altersgrenzen", "Age limits")),
    ("masterdata.birthdays", ("Geburtstage", "Birthdays")),
    ("masterdata.breathing-apparatus", ("Atemschutzgeräteträger", "Breathing apparatus wearers")),
    ("masterdata.complete", ("Komplettdaten", "Complete data")),
    ("masterdata.course-nominations", ("Lehrgangsvormerkungen", "Course nominations")),
    ("masterdata.course-year", ("Lehrgänge im Jahr", "Courses of the year")),
    (
        "masterdata.driver-license-checks",
        (
            "Führerscheinkontrollen: Nachweis für die Gemeinde",
            "Driving licence checks: proof for the municipality",
        ),
    ),
    ("masterdata.driver-licenses", ("Führerscheinkontrollen: Stand", "Driving licence checks: state")),
    ("masterdata.jubilees", ("Dienstjubiläen", "Service anniversaries")),
    ("masterdata.members", ("Mitgliederliste", "Member list")),
    ("masterdata.phones", ("Telefonliste", "Phone list")),
    ("masterdata.probation", ("Probezeit", "Probation")),
    ("masterdata.qualification-matrix", ("Qualifikationsübersicht", "Qualification matrix")),
    ("masterdata.signatures", ("Unterschriftenliste", "Signature list")),
    ("masterdata.strength", ("Personalstärke", "Personnel strength")),
    ("masterdata.vehicles", ("Fahrzeugliste", "Vehicle list")),
    ("promotions.candidates", ("Beförderungsvorschau", "Promotion preview")),
    ("promotions.list", ("Beförderungsliste", "Promotion list")),
    ("respiratory-protection.examinations-due", ("Fällige Eignungsuntersuchungen", "Examinations due")),
    ("respiratory-protection.fitness", ("Atemschutztauglichkeit", "Respiratory protection fitness")),
    ("respiratory-protection.minutes", ("Einsatzzeiten unter Atemschutz", "Time under breathing apparatus")),
    (
        "respiratory-protection.missing-this-year",
        ("Fehlende Nachweise im laufenden Jahr", "Missing evidence this year"),
    ),
    ("respiratory-protection.record", ("Atemschutznachweis", "Breathing apparatus record")),
    ("respiratory-protection.track-planning", ("Planung Übungsstrecke", "Training track planning")),
    ("training.instructor-hours", ("Ausbilderstunden", "Instructor hours")),
    ("training.participants", ("Teilnehmerliste", "Participants")),
    ("training.participation", ("Dienstbeteiligung", "Participation")),
    ("training.schedule", ("Dienstplan", "Training schedule")),
    ("training.service-book", ("Dienstbuch", "Service book")),
    ("training.signatures", ("Unterschriftenliste Dienst", "Signature list (session)")),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_phone_list() {
        assert_eq!(list_display_name("masterdata.phones"), Some(("Telefonliste", "Phone list")));
    }

    #[test]
    fn unknown_falls_through() {
        assert_eq!(list_display_name("unknown.list"), None);
    }
}
