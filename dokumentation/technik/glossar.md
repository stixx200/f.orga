# Glossar Fachbegriff ↔ Code

Der Code ist englisch, die Dokumentation deutsch. Diese Tabelle ordnet die Begriffe zu.


## Organisation und Personen

| Fachbegriff | Code |
| --- | --- |
| Feuerwehr, Gesamtwehr | brigade (Geltungsbereich `brigade`, Einstellung `brigade`) |
| Abteilung | `Department` (Geltungsbereich `department`) |
| Organigramm | `ChartDefinition` (Einstellung `masterdata.organization-chart`); Bereich = `ChartGroup`, Spalte = `ChartColumn`, Zeile = `ChartRow`, Bindung = `ChartBinding` (Funktion + Abteilung) |
| Sachgebiet (Stellvertreter je Sachgebiet) | `ChartNode.area` des importierten Organigramms; dieselbe Funktion in zwei Sachgebieten ist je eine eigene Funktion `office` |
| Abteilungstypen | `operational` (Einsatzabteilung), `youth` (Jugendfeuerwehr), `veterans` (Altersabteilung), `children` (Kinderfeuerwehr), `music` (Musikabteilung), `special-service` (Sonderdienst), `command` (Führungseinheit) |
| Wache, Gerätehaus | `Station` |
| Fahrzeug | `Vehicle` |
| Gerät | `EquipmentItem` |
| Gerätedatei eines Fahrzeugs (Prüfungen, Mängel, Dokumente) | `EquipmentItemEntity.forVehicleId`, `VehicleMirror` (Abgleich mit `masterdata.vehicle.changed`) |
| Fahrzeugseite | `/masterdata/vehicles/:id`, Reiter über `VEHICLE_TAB_POINTS` |
| Hauptuntersuchung (HU) / UVV-Prüfung / Sicht- und Funktionsprüfung des Fahrzeugs | `vehicle-hu-12`, `vehicle-hu-24` / `vehicle-uvv` / `vehicle-check` |
| Dokumente eines Fahrzeugs | Anhangstyp `equipment.vehicle-document` |
| Standort (aktueller Ort eines Geräts) | `location` |
| Person | `Person` |
| Mitgliedschaft | `Membership` |
| Übernahme in Einsatzabteilung / in Altersabteilung | transfer to operational / to veterans (`transfer-to-operational`, `transfer-to-veterans`) |
| Stammabteilung | primary department (`isPrimary`) |
| Lehrgang | `Course` |
| Lehrgangsteilnahme | `CourseAttendance` |
| Lehrgangsvormerkung | `CourseNomination` |
| Lehrgangstermin | `CourseRun` |
| Lehrgangsbedarf (Haben, Soll, Vorgemerkt je Lehrgang und Abteilung) | `CourseNeed`, Soll `targets` am Lehrgang |
| Gruppe (als Einheit einer Abteilung), Gruppenführer | `DepartmentGroup`, `leader` |
| Katalog, Katalogeintrag (Schlüssel) | `CatalogEntry` (`kind`, `key`) |
| Verwendung eines Katalogeintrags | catalog reference (`CATALOG_REFERENCES`, `catalog.inUse`) |
| Qualifikation | `Qualification` |
| Anderer Lehrgang (Sammellehrgang), Beschreibung | Lehrgang `other-course` mit `Course.describe`, `CourseAttendance.description`; Importziel `course:other-course` |
| Dienstgrad | `Rank` |
| Beförderung | `Promotion` |
| Mein Bereich (Self-Service) | `core.me.sections`, `*.self` |
| Ehrung | `Honor` |

## Einsatz

| Fachbegriff | Code |
| --- | --- |
| Einsatz | `Incident` |
| Einsatzbericht | `IncidentReport` |
| Hauptbericht / Nebenbericht | primary report / secondary report (`isPrimary`) |
| Leitstellennummer | `dispatchNumber` |
| Einsatzstichwort | `alarmKeyword` |
| Bemerkungen zu den Kosten des Einsatzes | `IncidentCosts` (`notes`), Recht `incidents.costs` |
| Beurteilung der Kostenpflicht (kostenpflichtig, Begründung) | `IncidentAssessment` / `AssessmentInput` (`chargeable`, `chargeableReason`), Tabelle `cost_recovery.incident_assessment`, vom Ersteller des Bescheids mit `cost-recovery.write` gesetzt |
| Vorgefertigte Begründungen der Kostenpflicht | `chargeableReasons` in `cost-recovery.general` |
| Statistikmerkmale des Einsatzes | `IncidentStatistics` (`Incident.statistics`, ändern mit `StatisticsUpdate`) |
| Bereitschaft (auf der Wache) | standby |
| Alarmiert (Nachalarmierung) / Ausgerückt / Eingerückt eines Fahrzeugs im Bericht | `alarmedAt` / `departedAt` / `returnedAt` am Fahrzeug des Berichts (`ReportVehicleEntity`) |
| Eigene Zeiten (Person oder Fahrzeug), geerbte Zeiten | own times (`from`/`to` bzw. `departedAt`/`returnedAt`, `null` = geerbt), `inheritedTimes`, wirksame Zeiten `effectiveTimes` |
| Entschädigung | `Compensation` |
| Auszahlungsexport (Datei für die Buchhaltung) | Exportprofil der Entschädigungen (`exportProfiles`, `payout_export.rs`) |
| Exportprofil | `ExportProfile` (`core-contracts`, `forga_core::export_profiles`) |
| Geschäftspartnerkonto, Geschäftspartner (SAP) | `bank.businessPartner` |
| Vertrag, Vertragskonto | `bank.contractAccount` |
| Nettofälligkeit | Quelle `dueDate` (Laufende + `dueDays`) |
| Positionstext | Quelle `positionText` (Vorlage) |
| Sachkonto, Kostenstelle, Auftrag | Quellen `glAccount`, `costCenter`, `order` (Vorlagen mit Zuordnung) |
| Verdienstausfall | `lossOfEarnings` |
| Beteiligte | involved parties |
| Sonstige Kräfte | other agencies |
| Freigabe des Berichts („Bericht freigegeben“; Entschädigung beruht darauf) | release of the report, Status `released-compensation` |
| Freigabe des Einsatzes („Einsatz freigegeben“; Voraussetzung für Kostenersatz und Abrechnung) | release of the incident, `billingReleasedAt` |
| Vorprüfung (Abteilungskommandant) | review, Recht `incidents.reports.review` |
| Sperre | lock |
| Ende bestätigt | `endConfirmed` |
| Gesamtwehrweite Einheit (schreibt eigene Berichte, z. B. EvD) | `IncidentUnit`, Register `INCIDENT_UNITS`, Feld `unit` am Bericht |
| Bericht einer Einheit (z. B. EvD-Bericht) | unit report (`departmentId: null`, `unit`), Dienst `INCIDENTS_UNIT_REPORTS` |
| Einsatz angelegt (Ereignis) | `incidents.incident.created` (`createdVia`: `ui`, `api`, `import`) |
| Parallelbetrieb mit MP-Feuer, führendes System | parallel operation, Einstellung `externalLeading` (`mp-feuer`), `externalEventsFrom` |
| Bericht aus MP-Feuer (von MP-Feuer geführt) | `managedBy: 'mp-feuer'` (`api`: von der externen API angelegt) |
| In f.orga weiterführen | take over (`POST …/reports/:id/take-over`) |

## Nachweise und Fristen

| Fachbegriff | Code |
| --- | --- |
| Erinnerung | `Reminder` |
| Frist | deadline |
| Nachweis | `Evidence` |
| Dienste (Modul) | `Training`, Modul `training` |
| Atemschutz | `RespiratoryProtection` |
| Eignungsuntersuchung | medical fitness examination |
| Prüfung (eines Geräts) | `Inspection` |
| Prüfart (Katalog „Prüfarten“, gemeinsam für alle Gerätetypen) | `InspectionType`, `InspectionTypeEntity` (`inspection_type`) |
| Formular einer Prüfart (keines, Dokument, ausfüllbar, Bestätigung) | `InspectionForm` |
| Erfasste Formularwerte bzw. Bestätigung einer Prüfung | `RecordedForm`, `Inspection.form` |

## Dienste

„Dienst“ ist der Oberbegriff für alles, was das Modul Dienste plant und mit Anwesenheit erfasst. Die Art des Dienstes legt seine Kategorie fest.

| Fachbegriff | Code |
| --- | --- |
| Dienst | session (`Session`, `SessionEntity`) |
| Art des Dienstes | session type (`SessionType`, `key`) |
| Entschuldigungsgrund (beruflich, privat, krank, Urlaub, sonstiges) | excuse reason (`ExcuseReason`: `work`, `private`, `sick`, `vacation`, `other`; `excuseReason` an der Anwesenheit) |
| Bemerkung zur Entschuldigung (nur Gruppenführer) | `note` an der Anwesenheit |
| Kategorie | `category` (`SessionCategory`) |
| Übungsdienst (Übung, Unterricht, Ausbildung) | `category: 'training'` |
| Sonderdienst (z. B. Unterstützung Gerätewart, Brandschutzerziehung, Brandsicherheitswache) | `category: 'special-service'` |
| Sonstiger Dienst (z. B. Sitzung) | `category: 'other'` |
| Entschädigungsart der Art | `compensation` (`training`, `special-service`, `fire-watch`, `none`) |
| Satz Sonderdienst (Satzung) | `TrainingRate` mit `kind: 'special-service'` |
| Dienstbeteiligung | participation, zählt nur Arten mit `countsForParticipation` |

Sonderdienste werden als Dienst erfasst, nicht als Einsatz. Für sie braucht es keine Abteilung vom Typ Sonderdienst; die Teilnehmer gehören zu den Abteilungen des Dienstes. Davon getrennt bleiben die tageweise entschädigten EvD-Dienste des EvD-Dienstplans (Modul Einsatzleiter vom Dienst).

## Kostenersatz

| Fachbegriff | Code |
| --- | --- |
| Kostenersatz | `CostRecovery` |
| Kostenbescheid | cost notice |

## System

| Fachbegriff | Code |
| --- | --- |
| Historie | history (`core.history`, `HistoryEntry`) |
| Einstellungen | settings (`Setting`) |
| Rolle | `Role` (Vorlage: `RoleTemplate`, `templateKey`) |
| Lehrgangsbeauftragter | Rollenvorlage `course-coordinator` |
| Berechtigung | `Permission` |
| Benutzer | `User` |
| Audit-Log | audit (`core.audit`) |
| Kern (Shell-Backend) | core |
| Importprofil | `ImportProfile` |
| Nicht zugeordnete Bezeichnung (Import) | `ImportUnmatched`, Zuordnung `mappings` |
| Nachschlageliste (Import) | `ImportLookup` |
| Gemerkte Zuordnung (Bezeichnung eines Imports → Eintrag oder Zusatzziel) | `RememberedMapping`, `MappingStore`; Listen `core.import_mapping` (`ImportMappings`, Tabellen-Import) und `mp_feuer.mapping` (`MpFeuerMappings`) |
| Ziel gelöscht / Ziel inaktiv (gemerkte Zuordnung) | `targetState` `deleted` / `inactive` |
| Weitere Spaltenüberschriften eines Importfelds | `ImportField.aliases` |
| Zusatzziel einer Nachschlageliste (z. B. „Keine Funktion – Verdienstausfall“) | `ImportLookupExtras`, `registerLookupExtras` |
| Ziel für Funktionstexte ohne Funktion (Einsatzpersonal) | `ImportFunctionTarget`, Schlüssel `incidents:during-working-hours` usw. |
| Gespeicherter Import (Profil, Zuordnung, Optionen, Kalenderadresse, Zeitplan, Löschen entfernter Termine) | `SavedImport`, Tabelle `core.saved_import`, Verfolgung `core.saved_import_entry` |
| Tabellen-Import | table import, `ImportService.run`/`runRows` mit `mappingList: 'core'` |
| Quelle eines Imports | `ImportSource` (`ImportContext.source`) |
| Einsatzpersonal (Importprofil) | `incidents.personnel` |
| Modul MP-Feuer, Datenübernahme | `mp-feuer` |
| Lauf (Datenübernahme) | run (`mp_feuer.run`, `MpFeuerRun`) |
| Datensatz (eines Laufs) | dataset (`mp_feuer.run_dataset`, `RunDataset`) |
| Teil (eines Datensatzes) | part (`MP_FEUER_PART_SIZE`) |
| Probelauf | dry run (`dry-run`) |
| Archiv (Transferdatei), Archivnummer | archive (`RunArchive`, `key`) |
| Gemerkte Auswahl (MP-Feuer) | `MpFeuerRemembered`, Einstellungsabschnitt `mp-feuer.remembered` |
| Export nach MP-Feuer | `MpFeuerExportAdapter` |

## Datenschutz

| Fachbegriff | Code |
| --- | --- |
| Modul Datenschutz (Datenschutzverwaltung, abschaltbar) | `privacy` (`modules/privacy`, Schema `privacy`, API `/api/privacy/…`, Tätigkeit `privacy.data-protection`); die Sicherheit (Step-up, Sitzungen, Aufbewahrungsplan) bleibt im Core |
| Einwilligungswirkung für andere Module | `CONSENTS` (`ConsentLookup`, `CONSENT_EFFECTS`), im Core `Consents` |
| Auskunft (Art. 15), lesbare Fassung | access report (`AccessReport`, `AccessReportService`), `describePerson` an `ExportSource` mit `DescribeContext`, Bereich `PersonDataSection` (Blöcke `fields`, `table`, `text`); Ablage `privacy.document` (`PrivacyDocument`) |
| Übergabe der Auskunft (in Mein Bereich bereitgestellt, persönlich, per Post) | handover (`AccessReportHandOver`, `AccessReportChannel`: `self-service`, `in-person`, `post`) |
| Personendaten eines Moduls (Meldung im Manifest) | `privacy.personData` im Manifest (`ModulePrivacy`), Startprüfung `assertPersonDataComplete` (`describePerson` und `PersonDataRegistry`) |
| Betroffenenanfrage, Datenschutzanfrage (Auskunft, Berichtigung, Löschung, Einschränkung, Widerspruch, Widerruf einer Einwilligung) | data subject request (`privacy.request`, `PrivacyRequest`, `kind`: `access`, `rectification`, `erasure`, `restriction`, `objection`, `consent-withdrawal`) |
| Eingegangen am, Weg | `receivedOn`, `channel` (`letter`, `email`, `in-person`, `my-area`) |
| Stand der Anfrage (eingegangen, in Prüfung, verlängert, erledigt, abgelehnt) | `status` (`received`, `in-review`, `extended`, `done`, `rejected`), `OPEN_REQUEST_STATUSES` |
| Frist (eingegangen + 1 Monat), Fristverlängerung, über die Verlängerung unterrichtet | `dueOn`, `deadline`, `extendedUntil`, `extensionReason`, `extensionNotifiedOn`; Aufgaben `privacy-request`, `privacy-extension-notice` |
| Bearbeiter | assignee (`assigneeId`, `GET /api/privacy/assignees`) |
| Antwortschreiben | reply letter (`GET /api/privacy/requests/:id/reply.pdf`, Bausteine `reply…`, `REPLY_TEXT_OF_KIND`) |
| Empfänger informieren (Art. 19) | recipients (`PrivacyRequest.recipients`, Auswahl aus dem Verzeichnis `RecipientOption`, `GET /api/privacy/register/recipients`) |
| Bezug des Widerspruchs (Verarbeitungstätigkeit, genauer Bezug) | `activityKey`, `activityName`; `activity` (Freitext, bei älteren Anfragen der einzige Bezug) |
| Löschprüfung, Datenbereich (löschen, anonymisieren, einschränken bis) | erasure check (`ErasureCheck`, `PersonDataHandler.erasure`/`erase`, `ErasureArea` mit `outcome` `delete`, `anonymize`, `keep`; `ErasureService`, `GET`/`POST /api/privacy/requests/:id/erasure`; Audit `privacy.erasure-executed`) |
| Vollständige Anonymisierung, Namensersetzung („N. N.“) | complete anonymisation (`PersonDataRegistry.anonymize`, `AnonymizeContext`, `replaceNames`, `ANONYMIZED_NAME`) |
| Einschränkung der Verarbeitung, eingeschränkte Person | processing restriction (`privacy.restriction`, `ProcessingRestrictionEntity`, `ProcessingRestriction`, `RestrictedPerson`; im Core `ProcessingRestrictions` mit `restrictedIds`, `isRestricted`; `PERSON_DIRECTORY.isRestricted`, `restrictedIds`; `Person.processingRestricted`; `assertNotRestricted`, `refuseRestricted`; Fehlercode `privacy.processingRestricted`) |
| Grund der Einschränkung (Richtigkeit bestritten, unrechtmäßig, Rechtsansprüche, Widerspruch wird geprüft, Aufbewahrungsfrist läuft) | `ProcessingRestrictionReason` (`accuracy-contested`, `unlawful-processing`, `legal-claims`, `objection-pending`, `retention`) |
| Einwilligung, Fassung, Widerruf | consent (`privacy.consent`, `ConsentEntity`, `PersonConsent`; Fassung `definition_version`, `withdrawn_on`, `withdrawn_via`; neue Fassung erteilt `superseded_on`) |
| Katalog der Einwilligungen, Vorlage, Wirkung in f.orga | consent catalog (Einstellungsabschnitt `privacy.consents`, `ConsentDefinition`, `CONSENT_TEMPLATES`), effect (`CONSENT_EFFECTS`, Vertrag `CONSENTS` mit `has`, `withEffect`) |
| Erteilt durch (Person, Erziehungsberechtigte), Weg der Einwilligung | `givenBy` (`person`, `person-or-guardians`), `ConsentWay` (`written`, `in-person`, `guardians`, `my-area`, `first-login`), `ConsentWithdrawalWay` |
| Einwilligungen erfassen und widerrufen | Recht `privacy.consents` |
| Minderjährig (unter 18) | minor (`OrganizationProvider.minors`, `PersonConsents.minor`, `MyConsents.minor`) |
| Berichtigung beantragen, als berichtigt vermerken | rectification (`POST /api/privacy/me/rectifications`, `PrivacyRequest.rectification`, `RectificationView`, Aufgabe `privacy-rectification`, Audit `privacy.rectification-corrected`) |
| Wert in der Historie unkenntlich machen („berichtigt, Wert entfernt am …“) | history redaction (`POST /api/privacy/history/:id/redact`, `core.history.redactions`, `redactedOld`, `redactedNew`) |
| Anmeldungen als Sie, Benutzer bei „Anmelden als“ benachrichtigen | impersonations (`GET /api/core/me/impersonations`, `MyImpersonation`, Einstellung `security.notifyImpersonation`) |
| Textbaustein (Vorlage / geprüft, Fassung) | text block (`privacy.texts`, `PrivacyTexts`, `PrivacyTextBlock`: `version`, `reviewedAt`, `reviewedBy`; Vorlagen `PRIVACY_TEXT_TEMPLATES`, Platzhalter `fillPlaceholders`) |
| Datenschutzhinweis, Fassung | privacy notice, version (Seite `/privacy-notice`, `privacy.notice`, `PrivacyNotice`, `composeNotice`) |
| Hinweis bei der ersten Anmeldung, „Zur Kenntnis genommen“ | first-login notice, acknowledgement (`GET /api/privacy/notice/state` → `SessionPrivacyNotice.due`, `privacy.notice_acknowledgement`, `NoticeAcknowledgementEntity`, `POST /api/privacy/notice/acknowledge`; Erweiterungspunkt `core.session.gate`) |
| Information nach Art. 13/14, „Information erteilt am“ | privacy information (`privacy.information`, `PrivacyInformationEntity`, `PrivacyInformation`, `UninformedPerson`) |
| Selbstauskunft in Mein Bereich, „Auskunft anfordern“ | self-service access (`privacy.selfServiceAccess`: `mode` `request`/`instant`, `contact`; `POST /api/privacy/me/requests`) |
| Verzeichnis der Verarbeitungstätigkeiten, Verarbeitungstätigkeit | record of processing activities, processing activity (`ProcessingRegister`, `RegisterActivity`, `PrivacyRegister`; `ProcessingActivity` in `privacy.activities` im Manifest, `CORE_ACTIVITIES`) |
| Betroffene, Datenkategorien, besondere Kategorien, Hinweis zur Rechtsgrundlage (je Tätigkeit) | `subjects`, `categories`, `health`, `healthNote`, `legalBasisHint` an `ProcessingActivity` |
| Ergänzung der Gemeinde je Tätigkeit (Rechtsgrundlage, weitere Empfänger, Drittland, Bemerkungen, geprüft am/von) | activity record (Einstellungsabschnitt `privacy.activities`, `PrivacyActivities`, `ActivityRecord`: `legalBasis`, `recipients`, `thirdCountry`, `remarks`, `reviewedAt`, `reviewedBy`) |
| Empfänger für alle Tätigkeiten | general recipients (`PrivacyActivities.general`, früher Einstellungsabschnitt `privacy.recipients`) |
| Herkunft eines Empfängers (Modul, Gemeinde, alle Tätigkeiten, API-Token, Konfiguration) | `RecipientSource` (`module`, `municipality`, `general`, `token`, `processor`) |
| Technische Empfänger, Auftragsverarbeiter | processors (`ProcessingRegister.processors`: E-Mail-Server, Anmeldedienst) |
| Felder der Personalakte, abgeschaltetes Feld, „Wofür?“ | person fields (Einstellung `masterdata.personFields`, `PersonFieldSettings.disabled`, `OPTIONAL_PERSON_FIELDS`, `PERSON_FIELD_PURPOSES`; Dienst `PersonFields`, `POST /api/masterdata/person-fields/clear`) |
| Zweck einer Liste, Anderer Zweck, Art der Personendaten einer Liste | list purpose (`ListPurpose`, `ListDefinition.purposes`, `LIST_PURPOSE_OTHER` mit `purposeNote`), `ListDefinition.personalData` (`ListPersonalData`: `names`, `contact`, `sensitive`, `health`), `purposeRequired` |
| Listen mit Kontaktdaten ausgeben | Recht `masterdata.lists.contact` |
| Daten Dritter, andere Person (nicht in den Stammdaten), Fundstelle | third party (`ThirdPartyRegistry`, `ThirdPartySource`, `ThirdPartyRef`, `ThirdPartyHit`; Anfrage `PrivacyRequest.thirdParty`; Verzeichnis `ProcessingActivity.thirdParties`) |
| Auskunft zu einer anderen Person, Löschung bei einer anderen Person | `POST /api/privacy/third-parties/access-reports`, `…/erasure` (`ThirdPartyErasureResult`: `anonymized`, `deleted`, `kept`) |
| Angaben zu Beteiligten (Aufbewahrung) | retention category `incidents.involved-parties` |
| Nachweise der Auskünfte, Dokumentation der Datenpannen, Laufberichte, Protokoll der Datensicherung (Aufbewahrung) | retention categories `privacy.access-reports`, `privacy.breaches`, `mp-feuer.run-reports`, `backup.run-log` |
| Technische Maßnahmen | technical measures (`TechnicalMeasure`, `TechnicalMeasureRegistry`, `CoreMeasures`) |
| Verantwortlicher, Datenschutzbeauftragter, Aufsichtsbehörde | controller, data protection officer, supervisory authority (`privacy.contacts`, `PrivacyContacts`: `controller`, `dpo`, `authority`) |
| Gesundheitsdaten (besondere Kategorie) | `health: true` an Feldern, Fristarten und Tätigkeiten |
| Leseprotokoll, Bereich des Leseprotokolls | access log (`privacy.access_log`, `AccessLogEntity`; Meldung über `AccessLog` des Core mit `record`, `registerArea`; Ablage und Abfrage `AccessLogStore` mit `query`, `forPerson`; Aufbewahrungskategorie `privacy.access-log`) |
| Zweiter Faktor, Einrichten, Wiederherstellungscode | MFA, TOTP, enrolment, recovery code (`core.user_mfa`, `MfaService`, `/api/core/mfa/…`) |
| Bestätigung mit dem zweiten Faktor beim Öffnen sensibler Daten (30 Minuten je Sitzung) | step-up (`POST /api/core/step-up`, `core.session.elevated_until`, `elevatedUntil`, Kennzeichen `stepUp` an Berechtigungen, `@StepUp()`, Fehlercode `auth.stepUpRequired`) |
| Recht, das auf die Bestätigung wartet | `locked` an `AuthenticatedUser` (`holds`, `needsStepUp`, `denied`), `stepUpPermissions` der Sitzung |
| Sensible Teile ausgeblendet bis zur Bestätigung | `sensitiveHidden` mit `stepUpAvailable` |
| „Bestätigt bis …“ (Plakette in der Kopfzeile) | `ElevationBadge` |
| Beim Anbieter bestätigen | Einstellung `oidc.stepUpViaProvider`, `POST /api/core/oidc/step-up` |
| Zweiten Faktor zurücksetzen | `DELETE /api/core/users/:id/mfa`, Audit `auth.mfa-reset` |
| Datenschutz verwalten | Recht `privacy.manage` |
| Datenpanne | data breach (`privacy.breach`, `PrivacyBreach`, `PrivacyBreaches`) |
| Bekannt geworden am, Meldung bis (72 Stunden) | `discoveredAt`, `notifyBy`, `BREACH_NOTIFICATION_HOURS`; Aufgaben `privacy-breach`, `privacy-breach-subjects` |
| Risiko (unwahrscheinlich, Risiko, hohes Risiko) | `BreachRisk` (`unlikely`, `risk`, `high`) |
| Meldung an die Aufsichtsbehörde, Aktenzeichen, nicht meldepflichtig | `authorityNotifiedOn`, `authorityReference`, `authorityNotRequired`, `authorityNote` |
| Benachrichtigung der Personen (Art. 34) | `subjectsNotifiedOn`, `subjectsNotifiedVia` (`BreachNotificationVia`) |
| Betroffene Personen ermitteln | affected persons (`AffectedPersons`, `POST /api/privacy/breach-tools/affected`, Quellen `audit` und `account`; `personIds` im Audit `lists.exported`) |
| Protokolle exportieren | protocols (`ProtocolRegistry`, `ProtocolSource`, `GET /api/privacy/breach-tools/protocols.xlsx`) |
| Alle Sitzungen beenden und alle Tokens widerrufen | lockdown (`POST /api/privacy/breach-tools/lockdown`, Audit `privacy.breach-lockdown`) |
| Stufe der Installation (Echt-, Test-, Entwicklungssystem) | stage (`FORGA_STAGE`: `production`, `test`, `development`; `ForgaStage`, `forgaStage()`, `isTestStage()`, `useStage()`) |
| Band „Testsystem – nur Demodaten“ | `StageBand` |
| Im Testsystem gesperrt | locked in test stage (`imports.lockedInTestStage`, `mp-feuer.lockedInTestStage`, `ImportProfile.personData`, `lockedInTestStage`) |
| Demodaten (erfunden, `pnpm run seed`) | demo data (`demoData` im Import) |
| Echtdaten im Testsystem (Wiederherstellung mit Begründung, Löschen nach 7 Tagen) | real data (`RestoreCheck.realData`, `realDataReason`, `realDataUntil`, `REAL_DATA_DAYS`, `deleteExpiredRealData`) |
| Sicherheitsheader | security headers (`securityHeaders`, `CONTENT_SECURITY_POLICY`, `PERMISSIONS_POLICY`) |
| Sichere Cookies | `CookiePolicy` (`Secure` bei `https://`-Adresse, HTTPS oder `FORGA_SECURE_COOKIES`) |
| Stand der Sicherheit (HTTPS, System) | security status (`GET /api/core/security/status`, `SecurityStatus`) |
| E-Mails ohne Namen | Einstellung `security` (`mailHealthWithoutNames`, `mailAllWithoutNames`) |
| Verletzte und Getötete im Personal sehen | Recht `incidents.injuries.read`, `Report.injuries` (`hidden`, `injured`, `killed`), `canSeeInjuries` |
| Reverse Proxy mit HTTPS | Dienst `caddy` (Profile `https`, `https-internal`), `docker/Caddyfile` |
| Abmeldung ohne Bedienung (Leerlaufzeit) | idle logout (`core.session.last_activity_at`, Einstellung `security.idleMinutesPrivileged`, `idleMinutesOther`, Kopfzeile `x-forga-idle`, Audit `auth.session-idle-ended`) |
| Angemeldet bleiben | persistent session (`remember` beim Login, `core.session.persistent`, Einstellung `security.allowRemember`) |
| Privilegiertes Konto (für die Sitzungsregeln) | `PermissionRegistry.isPrivilegedAccount` (Rechte mit `stepUp` oder `privileged`) |
| Angemeldete Geräte, anderes Gerät abmelden | own sessions (`MySession`, `/api/core/me/sessions`, `ref`, `shortUserAgent`, `shortAddress`) |
| Anfragebegrenzung, Anmeldesperre | rate limit (`RateLimits`, `core.rate_limit`, Bereiche wie `login`, `password-reset.address`, `info-terminal.search`) |
| Häufiges bzw. persönliches Passwort | `passwordProblem`, `assertPasswordAllowed`, Fehlercodes `auth.passwordCommon`, `auth.passwordPersonal` |
| Verschlüsselte Zugangsdaten (SMTP-Passwort, Client-Secret) | `ENCRYPTED_SETTING_FIELDS`, Präfix `enc:`, `SettingsService.secretState` |
| Datenbankrolle der Anwendung | `forga_app` (`docker/db/10-app-role.sh`, `FORGA_DB_APP_PASSWORD`) |
| Inhaltsverzeichnis der Sicherung prüfen | `forbiddenEntries`, `BackupsService.readList`, Fehlercode `backup.dumpForbidden` |
| Gesperrt seit | `core.user.locked_at`, `User.lockedAt`; Aufbewahrungskategorie `core.locked-accounts` |
| MCP-Server, Werkzeug (Tool) | Modul `mcp` (`forga-module-mcp`), `POST /api/mcp`, `tools.rs`, Recht `mcp.use` |
| Persönliches Zugriffstoken (eines Benutzers, z. B. für einen KI-Assistenten) | `core.api_token.kind = 'personal'`, `forga_pat_…`, `PersonalTokenInput`, Recht `core.tokens.personal`, `personal_tokens.rs` |
| Service-Token (eines technischen Benutzers) | `core.api_token.kind = 'service'`, `forga_…`, `ApiTokenInput` |
| Empfänger/System, Zweck, erlaubte Adressen eines API-Tokens | `ApiToken.recipient`, `purpose`, `allowedAddresses`; `tokenRecipientName`, Aufgabe `api-token-expiry` |
| Technische Empfänger und Auftragsverarbeiter | processors (`ProcessorRegistry`, `ProcessorSource`, Quelle `processor`) |
| Angaben für eine Datenschutz-Folgenabschätzung | DPIA export (`GET /api/privacy/register/export/:format?scope=dpia`) |
| Geräteschlüssel sperren (Notfall) | `LockdownRegistry`, `BreachLockdownResult.devices`, Audit `info-terminal.keys-blocked` |
| Metadaten von Fotos entfernen | `stripImageMetadata`, `ATTACHMENT_MAX_PER_RECORD` |
| Zeilen mit Meldungen entfernen, Umstellung abgeschlossen | `MpFeuerRuns.removeMessages`, `messagesRemovedAt`, `MESSAGES_KEEP_DAYS`, Regel `mp-feuer.messages` |
| Kalender-Abo je Abteilung | `departmentFeedToken`, `GET /api/training/feed-links` (`TrainingFeedLinks`) |

## Kleiderkammer

| Fachbegriff | Code |
| --- | --- |
| Persönliche Schutzausrüstung (PSA) | protective equipment |
| Artikel (Einsatzjacke, Handschuhe …) | `Article` (`ArticleEntity`) |
| inventarisierter Artikel / Verbrauchsartikel | `kind: 'inventory'` / `kind: 'consumable'` |
| Stück (mit Inventarnummer) | `Item` (`ClothingItemEntity`) |
| Träger | `holderId` |
| Ausgabe / Rücknahme | issue / return (`IssueEntity`, `kind`) |
| Waschen / Imprägnieren | care `wash` / `impregnation` (`CareEntity`) |
| Aussondern | retire (`status: 'retired'`) |
| Zählung (gezählter Bestand) | count (`ConsumableCountInput`, `counted`) |
| Kleiderwart | Rollenvorlage `clothing-officer` |
| Was eine Person noch hält | `PERSON_HOLDINGS` (Stammdaten-Vertrag) |

## Einsatzleiter vom Dienst

| Fachbegriff | Code |
| --- | --- |
| Einsatzleiter vom Dienst (EvD) | duty officer, Modul `duty-officer`, Rollenvorlage `duty-officer` |
| EvD-Dienst, Dienstplan | duty roster (`DutyAssignment`, `DutyAssignmentEntity`) |
| Art eines Dienstes im EvD-Dienstplan (tageweise, z. B. EvD) | duty kind (`DutyKind`, Einstellung `dutyKinds`) |
| EvD-Pauschale je Diensttag | duty compensation (`dutyCompensation`), Ereignis `duty-officer.duty.changed` |
| EvD-Bericht | Bericht der Einheit `duty-officer` (`DUTY_OFFICER_UNIT`) |
| „EvD-Bericht für jeden Einsatz anlegen“ | `reportRequired` (Einstellung `duty-officer.general`) |
| „Kein EvD bei diesem Einsatz“ | incident exemption (`IncidentExemptionEntity`) |
| erwarteter EvD-Bericht | `ExpectedReportEntity` |
| „EvD-Bericht fehlt“ | Frist `evd-report-missing` |

## Infoterminal

| Fachbegriff | Code |
| --- | --- |
| Infoterminal (Gerät an einer Wache) | terminal (`TerminalEntity`), Modul `info-terminal` |
| Geräteschlüssel, Einrichtungslink | device key (`fit_…`, gespeichert als `keyHash`, `keyPrefix`), Link `…/terminal#k=…`, Cookie `forga_terminal` |
| Abteilungen des Terminals, Abteilungsansicht | `departmentIds` am Terminal, gewählte Abteilung `departmentId` je Kiosk-Anfrage |
| Link anzeigen (verschlüsselt gespeicherter Schlüssel) | `keyEncrypted`, Server-Schlüssel `FORGA_SECRET_KEY`, Audit `info-terminal.link-shown` |
| Neuer Link, Widerrufen | rotate (`info-terminal.key-rotated`), revoke (`revokedAt`) |
| Zuletzt gesehen | `lastSeenAt` |
| Eintragung am Terminal | booking (`INCIDENTS_TERMINAL_BOOKING`), check-in (`TRAINING_TERMINAL_CHECK_IN`); im Einsatzbericht `bookedVia: 'info-terminal'`, `bookedAt`, `terminalId`, „am Terminal änderbar“ `terminalEditable`; in der Anwesenheit `checkedInVia: 'info-terminal'` |
| Namenskacheln, Namenssuche | members, person search (`/kiosk/members`, `/kiosk/persons`) |
| Zeitfenster | booking window (`bookingWindow()`, `afterEndMinutes`, `openEndHours`); bei Diensten `terminalCheckInWindow()` |
| Neuer Einsatz am Terminal | `createdVia: 'terminal'` |
| Kiosk-Seite | kiosk, Shell-Route `/terminal` (`frontend.kiosk` im Manifest), API `/api/info-terminal/kiosk/…` |
| Fahrzeugbeschriftung „Bezeichnung · Funkrufname (Abteilung)“ | `vehicleLabel(vehicle, departmentShortName)` |

## Persönlicher Zugang

| Fachbegriff | Code |
| --- | --- |
| Persönlicher Zugang | access link (`AccessLinkEntity`), Modul `personal`, eine Zeile je Person |
| Zugangsschlüssel, Link | access key (`fpa_…`, `keyHash`, `keyPrefix`), Link `…/personal#k=…`, Cookie `forga_personal` |
| Persönliche Ansicht | kiosk, Shell-Route `/personal`, API `/api/personal/kiosk/file` |
| Link erzeugen, anzeigen, widerrufen | `personal.link-created`, `personal.link-shown`, `revokedAt` |

## Führerscheinkontrolle

| Fachbegriff | Code |
| --- | --- |
| Führerschein (Klassen mit Befristung) | `driverLicense.classes` (`{ class, expiresOn }`), `documentExpiresOn` |
| Führerscheinkontrolle | `DriverLicenseCheck` (`method`: `in-person`, `transponder`, `barcode`, `legacy`; `originalPresented`, `checkedBy`) |
| Ersterfassung | erste Kontrolle `in-person`, Frist `driver-license-first-check` |
| Erneute Vorlage (aus konkretem Anlass) | `DriverLicenseRequest`, Frist `driver-license-request` |
| Anlassbezogen / zusätzlich regelmäßig | Einstellung `masterdata.driverLicense.mode`: `on-occasion` / `periodic` |
| Selbstkontrolle, Selbsterklärung | self-check (`MASTERDATA_LICENSE_SELF_CHECK`), `selfDeclaration` |
| Transponder, Barcode-Aufkleber | `DriverLicenseToken` (`kind`: `nfc`, `barcode`; `codeHash`) |
| Recht „Führerscheine kontrollieren“ | `masterdata.licenses.check` |
| Zielgruppe, überwachte Klassen, Qualifikationen für Fahrer | `monitoredClasses`, `driverQualifications` (Einstellung `masterdata.driverLicense`) |
| Stand (Klassen fehlen, überfällig, Vorlage angefordert, Ersterfassung fehlt, fällig, kontrolliert) | `DriverLicenseState` |
| Nachweis für die Gemeinde | Listenvorlage `masterdata.driver-license-checks` |

## Datensicherung

| Fachbegriff | Code |
| --- | --- |
| Datensicherung (Modul) | `backup` |
| Sicherung (Datei) | backup run (`BackupRun`, Tabelle `backup.run`), Datei `*.forgabackup` |
| Auslöser: geplant, „Jetzt sichern“, Sicherheitssicherung, hochgeladen, fremd | trigger `scheduled`, `manual`, `safety`, `upload`, `foreign` |
| Zielordner, Wurzel | `targetPath`, `FORGA_BACKUP_ROOT` |
| Passphrase, Kennwert der Passphrase | passphrase (`passphraseEncrypted`), `passphraseId` |
| Prüfen, Wiederherstellung testen | verify, `restoreTest` (`Verification`) |
| Aufbewahrung | retention (`keepCount`, `keepDays`, `keepUntil`) |
| Wiederherstellung | restore (`BackupRestore`, Tabelle `backup.restore`) |
| Wartungsmodus | maintenance (`503 maintenance`, `FORGA_MAINTENANCE_FILE`) |
| Vorige Datenbank | previous database (`<db>_before_<zeit>`) |

## Aufbewahrung

| Fachbegriff | Code |
| --- | --- |
| Aufbewahrungsplan | retention plan (`RetentionRegistry`, `RetentionService`) |
| Aufbewahrungsfrist je Datenkategorie | retention rule (Einstellung `retention`, `RetentionSettings`), Kategorie `RetentionCategory` |
| Unterart (z. B. Einsätze mit Besonderheiten) | subtype (`incidents.incidents:special`) |
| 30 Jahre aufbewahren (Sonderfall) | `retentionSpecial` am Einsatz |
| Grunddaten / Personalakte Ausgeschiedener | `masterdata.person-core` / `masterdata.person-file` |
| Vorlage „Kommunaler Aktenplan (Beispiel)“ | `RETENTION_TEMPLATE_MUNICIPAL` |
| Aktion nach Ablauf | `offer-archive`, `anonymize`, `delete`, `none`; nach Entscheidung `afterDecision` |
| Sonderfall prüfen | `specialCase` |
| Aussonderung, Aussonderungsfall | disposal, `core.retention_case` (`RetentionCase`), Recht `core.retention.manage` |
| Dem Archiv anbieten, angeboten | offer, `offered` |
| Fällig, übernommen, kassiert, zurückgestellt, erledigt | `due`, `accepted`, `destroyed`, `deferred`, `done` |
| Anbietungsverzeichnis, Export für das Archiv | offer export (`offerId`) |

## Modul-IDs

Die Modul-ID ist zugleich das Präfix der Berechtigungen und der Pfad in API und Oberfläche. Das Datenbankschema heißt wie die ID, mit `_` statt `-`.

| Modul | ID |
| --- | --- |
| Kern | `core` |
| Stammdaten | `masterdata` |
| Einsatzberichte | `incidents` |
| Dienste | `training` |
| Atemschutz | `respiratory-protection` |
| Entschädigungen | `compensation` |
| Geräte | `equipment` |
| Kostenersatz | `cost-recovery` |
| Beförderungen | `promotions` |
| Kleiderkammer | `clothing` |
| Einsatzleiter vom Dienst | `duty-officer` |
| Infoterminal | `info-terminal` |
| Persönlicher Zugang | `personal` |
| Datensicherung | `backup` |
| Datenschutz (Modul) | `privacy` |
