# Entwicklung

## Voraussetzungen

- Node.js 24 und pnpm 10 (`corepack enable`, Version aus `packageManager` in der `package.json`) für Frontend, Verträge und Werkzeuge
- Rust (Version aus `rust/Dockerfile`, `ARG RUST_VERSION`) für den Server
- Docker für die Datenbank

## Einrichten

```bash
pnpm install
docker compose -f docker/compose.dev.yml up -d # PostgreSQL auf Port 5433
```

Die Datei `apps/server/.env` enthält die Entwicklungswerte: `DATABASE_URL`, den Einrichtungsschlüssel `FORGA_SETUP_TOKEN` und einen festen Server-Schlüssel `FORGA_SECRET_KEY` nur für die Entwicklung (für die Links der Infoterminals und die Passphrase der Datensicherung). `pnpm run dev:server` lädt sie. Der Server spielt ausstehende Schemaänderungen beim Start selbst ein.

## Starten

Zwei Terminals:

```bash
pnpm run dev:server # Rust-Server (cargo run) auf Port 3000, Werte aus apps/server/.env
pnpm run dev        # Shell und Modul-Frontends (Vite)
```

| Dienst | Adresse |
| --- | --- |
| Shell (Einstieg) | http://localhost:4200 |
| Server | http://localhost:3000/api |
| Modul-Frontends | http://localhost:4201 … 4208 (`/modules/<id>/`, Ports in `tools/federation.mts`) |

- Die Shell leitet `/api` an den Server und `/modules/<id>/` an die Modul-Frontends weiter. Im Browser gibt es also nur eine Adresse.
- Die Ports stehen in `tools/federation.mts`.
- Beim ersten Aufruf einer leeren Datenbank erscheint die Ersteinrichtung. Sie legt den Feuerwehrnamen und das erste Administratorkonto an.

## Befehle

| Zweck | Befehl |
| --- | --- |
| Alles wie in der CI, vor jedem Commit | `pnpm run check` |
| Lint und Modulgrenzen | `pnpm run lint` |
| Typprüfung aller Projekte (`tools/typecheck-sources.mjs`: ein `tsc -b` für alle Projekte, danach jedes Projekt mit `tsc --noEmit` aus den Quellen, weil `tsc --build` Änderungen in Verträgen anderer Projekte übersehen kann) | `pnpm run typecheck` |
| Unit-Tests | `pnpm run test` |
| Rust-Tests (`cargo test --locked --workspace`) | `pnpm run rust:test` |
| Rust-Server bauen (Release, für die Integrationstests) | `pnpm run rust:build` |
| Integrationstests (PostgreSQL, Rust-Binär) | `pnpm run integration` |
| Alles bauen | `pnpm run build` |
| Demodaten einspielen (Server muss laufen) | `pnpm run seed` |
| E2E-Tests gegen eine frische Instanz (bauen, Datenbank neu, Server, Demodaten, Tests) | `pnpm run e2e:fresh` |
| E2E-Tests gegen eine laufende Instanz mit Demodaten | `pnpm run e2e` bzw. `pnpm exec nx e2e <projekt>` |
| Projektgraph | `pnpm exec nx graph` |

## Demodaten

`pnpm run seed` (`tools/seed.mts`) füllt eine laufende Instanz über die API mit erfundenen Daten. Echte Personen kommen nicht vor. Für die Ersteinrichtung einer leeren Datenbank nimmt es den Einrichtungsschlüssel aus `FORGA_SETUP_TOKEN` oder aus `apps/server/.env` (Entwicklung: `dev-setup-token`).

Verwaltung und sensible Daten verlangen den zweiten Faktor ([Step-up](datenschutz.md#zweiter-faktor-bei-sensiblen-daten-step-up)). Beim ersten Lauf richtet das Skript den Faktor des Administrators ein, gibt das Geheimnis aus (zum Eintragen in eine Authenticator-App) und legt es in `tmp/seed-totp.json` ab (anderer Ort über `FORGA_TOTP_FILE`); spätere Läufe nehmen es von dort oder aus `FORGA_ADMIN_TOTP_SECRET`. Nach dem Neuanlegen der Datenbank die Datei löschen. Demobenutzer mit sensiblen Rechten (z. B. `commander`, `administration`) richten ihren Faktor beim ersten Öffnen sensibler Daten im Browser ein; im Testsystem setzt ihn der Administrator in der Benutzerverwaltung zurück.

- Ersteinrichtung, falls nötig: „Freiwillige Feuerwehr Musterstadt“, Administrator aus `FORGA_ADMIN_USER` / `FORGA_ADMIN_PASSWORD` (Vorgabe `admin` / `sehr-geheim-123`). Server-Adresse aus `FORGA_URL` (Vorgabe `http://localhost:3000`). Die Ersteinrichtung braucht den Einrichtungsschlüssel in `FORGA_SETUP_TOKEN` (aus dem Protokoll des Servers oder derselbe Wert, mit dem der Server gestartet wurde).
- Einstellungen der Feuerwehr, BW-Vorlagen (Kataloge, Lehrgänge, Alarmstichworte, Vorlagewerte der Feuerwehrsatzung) und die Standardrollen.
- Vier Einsatzabteilungen, Altersabteilung und Jugendfeuerwehr, je ein Feuerwehrhaus und zehn Fahrzeuge.
- Rund 140 Personen über den Personenimport aus einer erzeugten Datei im Format des MP-Feuer-Exports `Personal.xlsx`, dazu Qualifikationen und Dienstgrade nach Dienstjahren.
- Ein Benutzer je Standardrolle: Benutzername = Schlüssel der Rolle (z. B. `commander`, `group-leader`), Passwort aus `FORGA_SEED_PASSWORD` (Vorgabe `demo-passwort-2026`). Abteilungskommandant, Gruppenführer und Mitglied gelten für die Abteilung Musterstadt und gehören zu passenden Personen dort: Der Abteilungskommandant hat das Amt und ist Kommandant der Abteilung, der Gruppenführer die Qualifikation Gruppenführer, das Mitglied ist Atemschutzgeräteträger, damit alle Abschnitte von „Mein Bereich“ Inhalt haben. Gerätewart und Atemschutzgerätewart haben ihre Qualifikationen.
- Drei Gruppen in Musterstadt; der Benutzer `group-leader` führt die 1. Gruppe.
- Lehrgangsplanung: Soll je Abteilung (u. a. Truppmann Teil 1 für die Jugendfeuerwehr, Atemschutz und Führungslehrgänge für Musterstadt, teils über dem Bestand), ein vergangener Termin Truppmann Teil 2 mit Ergebnissen (zwei bestanden, einer nicht), kommende Termine mit angemeldeten bzw. zugesagten Personen und weitere Vormerkungen ohne Termin.
- Bankverbindungen für 20 aktive Mitglieder mit erfundenen IBANs (gültige Prüfziffer, Bankleitzahl 00000000, die keine Bank nutzt).
- Einsätze seit Anfang des Vorjahres über den Import „Einsätze aus MP-Feuer“ aus einer erzeugten Datei im Format von `MP-EXCEL.xlsx`. Bei älteren Berichten ist der Einsatz freigegeben (alle Berichte freigegeben), bei jüngeren sind die Berichte freigegeben oder noch in Bearbeitung.
- Einsatzleiter vom Dienst: Vorlage der Dienstarten, EvD-Dienstplan für 16 Wochen über den iCal-Import (Importprofil `duty-officer.roster`) und einige neue Einsätze über die API nach dem Einschalten, die damit einen EvD-Bericht bekommen; die aus MP-Feuer importierten Einsätze haben keinen. Benutzer `duty-officer` mit der Rollenvorlage „Einsatzleiter vom Dienst“, verknüpft mit einer Person aus Musterstadt mit der Qualifikation Gruppenführer.
- Atemschutz-Nachweise (Untersuchung, Unterweisung, Belastungsübung, Einsatzübung) für alle Geräteträger: die meisten einsatzbereit, einige laufen bald ab, einige sind nicht einsatzbereit.
- Entschädigungen: Übernahme der freigegebenen Einsätze und abgeschlossenen Dienste der letzten zwei Jahre, einige Funktionsinhaber mit Pauschalen und ein ausgezahlter Lauf für das Vorjahr.
- Geräte: Vorlage DGUV 305-002, die Fahrzeuge und je Fahrzeug Atemschutz, Leiter, Elektro, Feuerlöscher, Funk und einzelne Schläuche mit früheren Prüfungen (einige überfällig) und einzelnen Mängeln.
- Kostenersatz: Behörde und Material in den Einstellungen; drei BMA-Fehlalarme zur Abrechnung freigegeben, zwei davon mit Bescheid (beim Erstellen als kostenpflichtig beurteilt), ein erlassener Bescheid und ein Entwurf.
- Beförderungen: Regeln aus der Vorlage VwV 2022 und eine Beförderungsliste (Entwurf) zur Hauptversammlung im Januar des Folgejahres.
- Arten von Diensten (Vorlage BW) und je Einsatzabteilung ein Übungsdienst alle zwei Wochen im laufenden Jahr; vergangene Dienste mit Anwesenheit, ältere als zwei Wochen abgeschlossen. Dazu vier Sonderdienste (Unterstützung Gerätewart, Brandschutzerziehung): drei vergangene mit Anwesenheit, abgeschlossen und mit dem Satz für Sonderdienste entschädigt, einer geplant.

Ein fester Zufallsstartwert je Schritt erzeugt bei jedem Lauf dieselben Daten. Ein erneuter Lauf legt nichts doppelt an, sondern aktualisiert nur.

## Tests

| Art | Werkzeug | Dateien |
| --- | --- | --- |
| Unit-Tests | Vitest (TypeScript), `cargo test` (Rust) | `*.spec.ts`, `#[cfg(test)]` in `rust/` |
| Integrationstests | Vitest mit `supertest` gegen das Rust-Binär | `apps/server/src/*.integration.ts` |
| E2E-Tests | Playwright gegen eine laufende Instanz, siehe [E2E-Tests](#e2e-tests) | Nx-Projekte `*-e2e` (`modules/<id>/<id>-e2e`, `libs/core/core-e2e`, `apps/shell-e2e`, `e2e/forga-e2e`) |

- Die Integrationstests laufen gegen die Datenbank aus `TEST_DATABASE_URL`. Ohne Angabe nutzen sie `forga_test` auf der Entwicklungsdatenbank (Port 5433).
- Die Integrationstests laufen gegen das Rust-Binär (`FORGA_RUST_BIN`, Vorgabe `rust/target/release/forga-server`; vorher `cargo build --release` in `rust/`). Es gibt keine Dateiliste: `pnpm run integration` führt alle `*.integration.ts` aus, `directory.integration.ts` nur mit `FORGA_FAKE_DIRECTORY_BIN` (Beispiel `fake_directory`).
- Vor jeder Testdatei löscht `resetTestDatabase()` (`apps/server/src/testing/test-database.ts`) die f.orga-Schemas; den Aufbau übernimmt der Migrator des Rust-Binärs (`forga-server migrate`).
- `testing/test-app.ts` startet das Rust-Binär gegen die leere Testdatenbank (`startTestApp`; Neustart, wenn sich eine beobachtete Umgebungsvariable ändert) und führt die Ersteinrichtung aus (`setUp`). Alles außer HTTP erledigt `TestApp`: SQL auf der Testdatenbank (`test.sql`, `test.insert`), der Speicher-Briefkasten (`test.mail`: gesendete Mails, `failWith`) und die Ereignisse des Servers (`test.events.subscribe`, `test.events.publish`). Der Server sammelt E-Mails nur im Speicher (`FORGA_MAIL_TRANSPORT=memory`) und schaltet den automatischen Versand der Sammel-E-Mail, die tägliche Aufbewahrungsprüfung und die tägliche Ampelprüfung ab (`FORGA_DIGEST_SCHEDULER=off`, `FORGA_RETENTION_SCHEDULER=off`, `FORGA_STATUS_SCHEDULER=off`).
- **PostgreSQL-Werkzeuge** (`pg_dump`, `pg_restore`, `psql` der Version 17) braucht das Modul Datensicherung, auch `backup.integration.ts`. Sie kommen aus `FORGA_PG_BIN` (Ordner, relativ zum Repository) oder aus dem `PATH`; die CI installiert `postgresql-client-17` aus dem PGDG-Repository (`/usr/lib/postgresql/17/bin`). Die Verbindung kommt aus `TEST_DATABASE_URL`. Fehlen die Werkzeuge lokal oder sind sie älter: `FORGA_PG_BIN=tools/pg-docker pnpm run integration`. Die Wrapper in `tools/pg-docker/` rufen das gleichnamige Werkzeug im Datenbank-Container von `docker/compose.dev.yml` auf (`docker exec`, Container `FORGA_PG_CONTAINER`, Standard `docker-db-1`) und reichen Benutzer, Passwort und Datenbank aus den `PG*`-Variablen weiter (Host und Port nicht, im Container gilt der Socket). Für den Entwicklungsserver: `FORGA_PG_BIN=<repository>/tools/pg-docker` und `FORGA_BACKUP_ROOT=<ordner>` in `apps/server/.env` eintragen; ohne `FORGA_BACKUP_ROOT` zeigt das Modul nur einen Hinweis. Nach einer Wiederherstellung beendet sich der Server; `pnpm run dev` neu starten.
- Testdateien:
 - `backup.integration.ts`: Rechte (`backup.manage`, kein API-Token), ohne `FORGA_BACKUP_ROOT` nur lesbar, Passphrase verschlüsselt und nur schreibbar (nicht in Antworten, Historie mit `••••••`), Ziel unterhalb der Wurzel, „Jetzt sichern“ mit Prüfung, Wiederherstellung testen in eine temporäre Datenbank, Herunterladen mit Audit, fremde und hochgeladene Dateien, Löschen, geplante Sicherung mit Aufbewahrung, Fehlschlag mit Aufgabe und E-Mail an `backup.notify`, Ablehnung bei falschem Namen, falscher Passphrase und neuerer Version, gescheitertes Einspielen lässt die Datenbank unverändert, Wiederherstellung mit Wartungsmodus (`503`), Tausch der Datenbanken und Abschluss nach dem Neustart (eigene, temporäre Datenbanken `<testdatenbank>_restore_…`/`_before_…`)
  - `privacy-module.integration.ts`: Modul Datenschutz abgeschaltet: Endpunkte `modules.inactive` (auch der öffentliche Hinweis), keine Einschränkung in Personenliste, Suche und Aufgaben, Telefon- und Geburtstagsliste ohne Einwilligungsfilter, kein Leseprotokoll, Step-up, Sitzungen und Aufbewahrung wirken weiter; wieder eingeschaltet gelten Einschränkung und Einwilligungen wieder
 - `privacy.integration.ts`: Datenschutz Phase 2: Recht `privacy.manage` mit Step-up, Einstellungen Datenschutz, versionierte Textbausteine, Datenschutzhinweis mit Fassungen, PDF und erster Anmeldung (auch Impersonation), Information nach Art. 13/14, Betroffenenanfragen mit Frist als Aufgabe, Verlängerung, Antwortschreiben, Empfängern und Abschluss, „Auskunft anfordern“ in Mein Bereich, Einschränkung der Verarbeitung mit Wirkung in Stammdaten, Suche, Listen, Fristen, Einsätzen, Atemschutz, Entschädigung, Kleiderkammer, Beförderungen, Diensten und Infoterminal
 - `security.integration.ts`: Einrichtung und Anmeldung, CSRF-Schutz, Rechte je Abteilung, API-Tokens, Modulsperre (auch Listen und Importe), Rechte aus Rollenvorlagen bei Installation und Update, Historie mit Lesezugriff und ohne Geheimnisse, Sitzungsende nach Passwortänderung, fehlgeschlagene Ereignis-Handler, keine Rechteausweitung über Benutzer- und Rollenverwaltung
 - `catalog.integration.ts`: Löschen von Katalogeinträgen: unbenutzt (mit Recht und Historie), benutzt in einer Personalakte, im Personal eines Einsatzberichts und in Einstellungen (Funktionspauschale, Beförderungsregel, Probezeit-Qualifikationen) mit `catalog.inUse` je Modul, vom Code benötigte Einträge (`catalog.required`)
 - `masterdata.integration.ts`: Katalogvorlagen, Organisation, Personen mit Probezeit und Aufnahme, Sichtbarkeit und sensible Felder je Abteilung, maskierte Historie, Lehrgangsplanung (Prüfung der Vormerkungen, Sammeländerung, nicht bestanden schließt die Vormerkung, Bestätigung bei vorhandenen Qualifikationen, gesperrte Termine, Bedarf nach zugelassenem Status), Lehrgangsbeauftragter, Austritt mit Ereignis, `PERSON_DIRECTORY`, Ehrungsurkunden als Serien-PDF, Ämter und Dienstgrade je Berechtigungsbereich, Verschieben von Abteilungen (Rollenrecht, Audit, Zyklen), Plausibilität von Status, Alter und Daten, keine Übernahmen im Voraus
 - `incidents.integration.ts`: Einsätze und Berichte, Entschädigung, Prüfregeln, Fertigmelden mit bestätigten Warnungen, Zurückgeben (mit E-Mail an den Verfasser), Freigabe des Berichts mit Sperre und Ereignis, Freigabe des Einsatzes (nur mit allen Berichten, Recht, Sperre, Zurücknehmen), Sperre aufheben, Import freigegebener Berichte (Sperre, Einsatzfreigabe, Schreibrecht der Abteilung), Hauptberichtwechsel, Historie und Leserechte, Fristen, externe API, Listen, Abrechnungsexport, Dienstplan mit iCal-Import, Jahresstatistik mit Korrekturen und Export in die Landesvorlage
 - `training.integration.ts`: Modulname „Dienste“, Arten von Diensten mit Kategorie (Sonderdienste der Vorlage), Filter nach Kategorie, Sonderdienste ohne Einfluss auf die Dienstbeteiligung, Planung, Serien und Übernahme eines Zeitraums je Abteilung, Anhänge (entfernt mit dem Dienst), Anwesenheit, Abschluss mit Ereignis, Dienstbeteiligung, QR-Check-in (unbestätigt sperrt den Abschluss, während der Bearbeitung eingegangene Check-ins bleiben erhalten, erneutes Speichern bestätigt), wechselnder Code (alter oder gefälschter abgelehnt) nur für Mitglieder der Abteilungen, Prüfung der Zeiten und kein Erfassen oder Abschließen vor Beginn, Kalender-Abo, Import und Dienstbuch
 - `respiratory-protection.integration.ts`: Geräteträger je Abteilung, Untersuchungen nur mit Recht für Gesundheitsdaten (Ergebnis Pflicht, „gültig bis“ nach dem Datum und im Intervall, „Bedenken“ nur für Berechtigte sichtbar), Mindestarbeit der Belastungsübung, Nachweise aus Diensten und Einsatzberichten (Ersetzen, Zurückziehen, Stichwort und Nummer), Ampelwechsel mit E-Mail an den Atemschutzgerätewart (nachgeholt nach fehlgeschlagenem Versand), Schutz fremder Nachweise, einstellbare Regel, Listen, Fristen und Import mit Ergebnis
 - `duty-officer.integration.ts`: Dienstplan (Vorlage der Dienstarten, iCal-Import, Pauschale über das Ereignis, Blatt „EvD-Dienste“, Rechte), EvD-Bericht zu neuen Einsätzen (auch als einziger Bericht auf Wunsch) aus Oberfläche und API (nicht beim Import, nicht bei ausgeschalteter Einstellung), Verfasser aus dem Dienstplan, Schreibrecht des EvD statt der Abteilungsschreiber, Freigabe, „Kein EvD bei diesem Einsatz“ und „EvD-Bericht anlegen“, Aufgabe „EvD-Bericht fehlt“, Posten zur Stammabteilung und `dutyOfficerReportPaid`, „Personal EvD“ im Kostenbescheid und Erlass erst nach Freigabe des EvD-Berichts, inaktives Modul
 - `compensation.integration.ts`: Posten aus Freigaben und Diensten ohne Doppelung (auch bei Übernahme), Sonderdienste mit eigenem Satz („Sonderdienst · …“, nur Status aus `paidStatuses`), Sichtbarkeit je Abteilung, Lauf mit Prüfung, Verdienstausfall und Abschluss, Excel und Überweisungsdatei, Korrekturposten, Posten von Hand, Funktionspauschalen, Jahressummen und Listen
 - `cost-recovery.integration.ts`: Einsätze zur Abrechnung mit Beurteilung der Kostenpflicht (Begründung, vorgefertigte Begründungen, Sperre bei geltendem Bescheid) und Vorschlag, Berechnung nach VOKeFw und Satzung (Takt, Fahrzeugzeiten), Begründungspflicht, Erlass mit PDF, Sollstellung (Excel und CSV mit gewählten Spalten), Widerspruch, Zahlungsimport (mit Teilzahlung), Personal nach Laufbahn, Tatbestand aus dem Bericht, Änderungsbescheid, Listen, Adressbuch
 - `equipment.integration.ts`: Vorlage DGUV 305-002 (Fahrzeuge nach Gewichtsklasse, Schläuche als Einzelstücke) und Fahrzeuge, Geräte je Abteilung, reduzierte Ansicht für Meldende, erste Fälligkeit aus Beschaffung oder übernommenen Prüfungen, eigene Intervalle, Barcode und RFID-Chip mit Code-Suche (auch für Meldende), Prüfungen mit Qualifikationshinweis und Datumsprüfung, Korrigieren und Stornieren, Prüfung nach Wäsche, Sammelbuchung (Prüfung, fällig setzen, Standort), Mängel mit Status (nicht bestanden bleibt fällig, behoben nur mit Erledigung und danach „in Prüfung“), Atemschutzgeräte beim Atemschutzgerätewart (Mängel, E-Mails, Fristen), Sperre bei überfälliger Prüfung, Etiketten, Verwendung im Bericht und Dienst nur mit Zugriff darauf, Prüfungen nach Einsatz, Aussonderung, Schutz der Organisation, Listen, Fristen, Suche und Import je Prüfart
 - `clothing.integration.ts`: Artikelvorlage, Stücke mit Ausgabe und Verlauf der Person, Barcode und RFID-Chip mit Code-Suche, Wäsche und Imprägnieren, Prüfungen, Austritt nur ohne zugeordnete Schutzausrüstung; Datumsprüfungen (Zukunft, vor Anschaffung oder letzter Rücknahme), keine Ausgabe an die Altersabteilung, Sperre nach nicht bestandener Prüfung (Frist bleibt) und „zur Wäsche“, überfällige Prüfung nur mit Bestätigung, Ausgabe und Rücknahme mehrerer Stücke (alle oder keines), Stornieren mit Grund, Größen gegen den Artikel, inaktive Artikel, Bestand nach Größe mit Mindestbestand und Zähler der Verbrauchsartikel, Größen der Person, Code-Suche eigener Stücke für Mitglieder
 - `mp-feuer.integration.ts`: Modul MP-Feuer mit erzeugten Transferdateien (`testing/mp-feuer.ts`): Ablehnung fremder Dateien, Archive mit Vorschlag und gemerkter Abteilung, Datensätze in Reihenfolge, Probelauf ohne Änderung und Pflicht zum Probelauf, Übernahme im Hintergrund mit Zählern, Bericht und CSV, `managedBy: mp-feuer`, gelöschte Zeilen, Audit je Lauf und Teil, idempotente Wiederholung, Verwerfen, Einsätze erst ab einem Datum; Zuordnungen in `mp_feuer.mapping` (nicht an den Einträgen, nicht in der Liste des Tabellen-Imports) mit Zusatzzielen, Sammeleintrag, Löschen und inaktivem Ziel; Teile mit ungeteilten Einsätzen, Fortschritt, ein Lauf zugleich, Abbruch nach einem Teil und Ergänzung durch einen neuen Lauf, unterbrochener Lauf; Rechte, gesperrte Datensätze, abgeschaltete Module
 - `mp-feuer-parallel.integration.ts`: Parallelbetrieb über Läufe des Moduls: gemerkte Auswahl, Schutz der Berichte, gemeldete Freigaben, Korrekturen, Weiterführen in f.orga
 - `import-mappings.integration.ts`: gemerkte Zuordnungen des Tabellen-Imports: nach der Übernahme gemerkt, im nächsten Import angewandt, inaktives Ziel nicht angewandt, Löschen mit Audit, Zusatzziele, `managedBy: import`, Recht eines Importprofils
 - `other-course.integration.ts`: Sammellehrgang „Anderer Lehrgang“: BW-Vorlage (Lehrgang ohne Qualifikation), Beschreibung Pflicht (auch bei „Teilnahme erfassen“), „bestanden“ je Beschreibung, Anzeige in „Lehrgänge im Jahr“, nicht im Lehrgangsbedarf und nicht in der Qualifikationsmatrix; Werdegang-Import mit Ziel `course:other-course` (Teilnahme mit Beschreibung, ohne Qualifikation, wiederholt unverändert) und mit Lehrgangsnamen (Teilnahme vermittelt die Qualifikationen)
 - `career-deputy-office.integration.ts`: Werdegang-Import von Ämtern: „2. Stellv. Abteilungskommandant“ wird `deputy-department-commander`, ein Stellvertreter ohne Katalogeintrag („Stellv. Atemschutzgerätewart“) bleibt offen (`masterdata.import.unknownCatalogEntry`)
 - `oidc.integration.ts`: Anmeldung über einen nachgebildeten OpenID-Anbieter: aus bis eingerichtet, geheimes Client-Secret, Verknüpfung über die E-Mail-Adresse, danach über das Subject, unbekannte Konten, gefälschter State, abgelaufene Anmeldung, Verknüpfung lösen
 - `promotions.integration.ts`: Auswertung mit fehlenden Bedingungen und Vorschau, Sichtbarkeit je Abteilung, Ausschluss (auch ausgegraut im Entwurf), Liste mit Vorschlägen der Abteilung, Begründungspflicht, Beschluss, Urkunden, Durchführung in die Personalakte, Audit-Einträge zu Beschluss und Durchführung, Zählung nur sichtbarer Einträge in der Übersicht, Ablehnung bei geändertem Dienstgrad
 - `self-service.integration.ts`: „Mein Bereich“ eines Mitglieds: eigene Akte ohne interne Bemerkungen, Kontaktdaten und Bankverbindung mit Versionsprüfung, Dienste der eigenen Abteilung mit Entschuldigung und Zurücknehmen, eigener Atemschutzstand, Mangelmeldung mit Gerätesuche, Foto als Anhang (Typprüfung) und E-Mail an den Gerätewart der Abteilung und eigenen Meldungen; kein Zugriff auf fremde Daten
 - `retention.integration.ts`: Aufbewahrungsplan: ohne Fristen wird nichts gelöscht, Rechte (`core.retention.manage`, Probelauf mit eigenen Regeln nur für Verwalter der Einstellungen), Vorlage „Kommunaler Aktenplan (Beispiel)“ erst mit Speichern (wirksame Frist der Grunddaten), Probelauf je Unterart mit „30 Jahre aufbewahren (Sonderfall)“ (Rechte, Audit, Historie), Anonymisieren von Einsätzen ohne Änderung der Jahresstatistik, Anbieten mit ZIP-Export (Anhänge, Verzeichnis, CSV, JSON), Kassation und Löschen samt Anhängen, Zurückstellen, Übernahme und Anonymisieren der Personalakte (auch Daten anderer Module), Blockade durch offenen Kostenbescheid, Aufräumen fälliger Fälle, Historie in einem Zug löschen
 - `setup.integration.ts`: gleichzeitige Ersteinrichtung legt genau einen Administrator an
 - `shell-foundations.integration.ts`: Personenimport mit MP-Feuer-Überschriften (Vorschläge, Probelauf, Anlegen fehlender Abteilungen, Idempotenz), Listen als JSON, PDF, Excel und CSV, Fristen und Sammel-E-Mail

## E2E-Tests

Playwright-Tests liegen in eigenen Nx-Projekten (`type:e2e`), vom Plugin `@nx/playwright` erkannt über `playwright.config.ts`. Gemeinsame Hilfen und Basis-Konfiguration stehen unter `e2e/support/` und `e2e/playwright.base.ts`. Die Tests bedienen die Oberfläche wie die Benutzer aus `pnpm run seed`, brauchen eine laufende Instanz mit Demodaten und laufen nacheinander (`workers: 1`, `pnpm run e2e` mit `--parallel=1`), weil sie diese teilen.

| Projekt | Ort | Inhalt |
| --- | --- | --- |
| `<modul>-e2e` | `modules/<id>/<id>-e2e` | Tests des jeweiligen Moduls (z. B. `equipment-e2e`) |
| `core-e2e` | `libs/core/core-e2e` | Verwaltung/Sicherheit der Shell (Rollen, MFA, Module, Impersonation, …) |
| `shell-e2e` | `apps/shell-e2e` | Shell (Passwort, Suche, Datenschutz-Export) |
| `forga-e2e` | `e2e/forga-e2e` | Übergreifendes (Importe, Fahrzeuge mit Geräten) |

### Ausführen

```bash
pnpm exec playwright install chromium # einmalig: der Browser der Tests
pnpm run e2e:fresh # alles: bauen, frische Instanz, Demodaten, alle e2e-Projekte
pnpm run e2e:fresh -- shell-e2e --headed
pnpm exec nx e2e equipment-e2e # ein Projekt gegen eine schon laufende Instanz
```

`pnpm run e2e:fresh` (`tools/e2e.mts`) arbeitet wie das Docker-Image, nur ohne Container:

1. Rust-Server (`cargo build --release` in `rust/`; mit `FORGA_E2E_RUST_BIN` wird ein anderswo gebautes Binär genommen), Shell und Modul-Frontends bauen (`nx run-many -t build`, mit Nx-Cache; `--no-build` überspringt das).
2. Die Datenbank `forga_e2e` auf der Entwicklungsdatenbank löschen und neu anlegen (`FORGA_E2E_DATABASE_URL`, Vorgabe `postgresql://forga:forga@localhost:5433/forga_e2e`; die Datenbank `forga` lehnt das Skript ab).
3. Den Rust-Server (er legt das Schema beim Start selbst an) auf Port 3100 starten (`FORGA_E2E_PORT`). Er liefert die gebauten Frontends selbst aus (`FORGA_WEB_DIR` mit `shell` und `modules/<id>`, Verweise auf die Build-Ordner in einem temporären Ordner des Systems), mit `FORGA_STAGE=development` (`FORGA_E2E_STAGE`), neuem `FORGA_SECRET_KEY` und Einrichtungsschlüssel, `FORGA_PUBLIC_URL` (Links der Infoterminals), E-Mails nur im Speicher, ohne geplante Hintergrundläufe (Sammel-E-Mail, Aufbewahrung, Ampel, Datenschutz, Sicherung), mit Sicherungen nach `dist/e2e/backups` (`FORGA_BACKUP_ROOT`, bei einem frischen Lauf geleert; `pg_dump`, `pg_restore` und `psql` der Version 17 aus `FORGA_PG_BIN` oder dem `PATH`, lokal z. B. `FORGA_PG_BIN=<repository>/tools/pg-docker`) und mit Kalenderimporten von lokalen Adressen (`FORGA_IMPORT_URL_ALLOW_PRIVATE=true`, der Test liefert den Kalender selbst aus).
4. `pnpm run seed` gegen diese Instanz.
5. `nx run-many -t e2e` (bzw. die genannten e2e-Projekte) und danach den Server beenden.

Server-Protokoll, Server-Schlüssel und die Geheimnisse des zweiten Faktors liegen in `dist/e2e`, Ergebnisse und Traces je Projekt in `dist/e2e-results/<projekt>`, HTML-Berichte in `dist/e2e-report/<projekt>`.

Zum Schreiben neuer Tests die Instanz stehen lassen und einzelne Projekte wiederholen:

```bash
pnpm run e2e:fresh -- --serve # frische Instanz mit Demodaten, läuft bis Strg+C
pnpm run e2e:fresh -- --serve --reuse # später: dieselben Daten wieder starten (ohne neue Datenbank und Seed)
FORGA_E2E_URL=http://localhost:3100 FORGA_TOTP_FILE=dist/e2e/totp.json TZ=Europe/Berlin pnpm exec nx e2e shell-e2e -- --ui
```

`pnpm run e2e` allein testet gegen `FORGA_E2E_URL` (Vorgabe `http://localhost:4200`, die Entwicklungsumgebung aus `pnpm run dev` mit `pnpm run seed`; Geheimnisse des zweiten Faktors dann aus `tmp/seed-totp.json`). Browser ist das Playwright-Chromium, lokal wie in CI; `FORGA_E2E_CHANNEL=chrome` nimmt das installierte Chrome. `TZ=Europe/Berlin` hält die im Test berechneten Daten in der Zeitzone des Browsers.

### CI

In `.github/workflows/ci.yml` (Job `rust`) laufen die E2E-Tests mit `nx run-many -t e2e --parallel=1 --skip-nx-cache` gegen das Release-Binär (`FORGA_E2E_RUST_BIN`). Playwright startet über `webServer` eine frische Instanz mit `tools/e2e-serve.mts` (Datenbank `forga_e2e`, Demodaten; in CI wird ein Restprozess auf dem E2E-Port beendet und die Datenbank neu angelegt). Die E2E-Instanz setzt `FORGA_LOGIN_LOCK=off`, damit Anmeldesperren Integrationstests vorbehalten bleiben und UI-Retries den Lauf nicht ausbremsen. Schlägt der Lauf fehl, hängt der Job HTML-Bericht, Traces und Server-Protokoll als Artefakt `rust-e2e-report` an (14 Tage), soweit vorhanden. Lokal bleibt `pnpm run e2e:fresh` der Weg für eine frische Instanz; mit `FORGA_E2E_KEEP=1` kann `e2e-serve` die Instanz für weitere lokale Läufe offen halten.

### Tests schreiben

- `test` und `expect` aus `e2e/support` importieren (relativ zum Test, z. B. `../../../../e2e/support`), nicht aus `@playwright/test`: Dieses `test` schließt nach jedem Test die Browser-Kontexte, die `login` und `openTerminal` geöffnet haben.
- Hilfen in `e2e/support/index.ts`:
 - `login(browser, USERS.commander)` öffnet einen neuen Browser-Kontext und meldet an. `USERS` nennt einen Benutzer je Standardrolle (Passwort `PASSWORD`, beim Administrator `ADMIN`). Ist der Datenschutzhinweis fällig, bestätigt `login` ihn (`acknowledgePrivacyNotice: false` lässt die Seite stehen). Hat der Benutzer Rechte mit zweitem Faktor, bestätigt `login` die Sitzung über die API (`stepUp: false` lässt das aus, z. B. um den Step-up-Dialog zu testen); beim ersten Mal richtet es den Faktor ein.
 - `stepUp(page, username)` bestätigt eine Sitzung erneut, `totpCode(username)` liefert den nächsten gültigen Code zum Eintippen in den Dialog. Jeder Code gilt nur einmal; die Hilfen merken verbrauchte Zeitschritte in `FORGA_TOTP_USED_FILE` (neben den Geheimnissen), damit getrennte `nx e2e`-Prozesse sich nicht gegenseitig Codes stehlen, und warten nur, wenn auch der nächste Schritt schon verbraucht ist.
 - `navigate(page, 'Einsätze')` öffnet einen Eintrag des Menüs, `choose`, `chooseFirst` wählen in Mantine-Auswahlfeldern, `section` öffnet einen Abschnitt des Berichtseditors, `row` findet eine Tabellenzeile (auf der Seite oder in einem Bereich), `panel(page, 'Titel')` eine Karte mit Überschrift.
 - `download(page, () => link.click())` liefert Dateiname und Inhalt eines Downloads.
 - `chooseFiles(page, 'Datei', { name, mimeType, buffer })` wählt Dateien in einem Dateifeld über den Dateidialog des Browsers; `choose` und `chooseFirst` nehmen statt der Seite auch einen Teil davon (z. B. ein Formular), wenn eine Beschriftung mehrfach vorkommt.
 - `rememberTotpSecret(username, secret)` merkt das Geheimnis eines in der Oberfläche eingerichteten zweiten Faktors, danach liefert `totpCode` dessen Codes.
 - `e2e/support/fixtures/mp-feuer.ts` baut erfundene MP-Feuer-Transferdateien (`transferZip`, `mpPerson`, `mpIncident`, `mpCrew`) wie die Integrationstests.
 - `api(page, 'POST', 'masterdata/…', body)` ruft die API mit der Sitzung der Seite auf (Testdaten vorbereiten), `waitForApi(page, path, done)` wartet auf das Ende eines Hintergrundlaufs (z. B. Datenübernahme, Auskunft als PDF) statt fester Pausen.
 - `openTerminal(browser, adminPage)` legt ein Infoterminal an einer Wache an und öffnet seinen Link in einem eigenen Kontext wie ein Tablet in der Fahrzeughalle; `openKiosk(browser, link)` öffnet einen in der Oberfläche angezeigten Link.
 - `isoDate(tage)`, `germanDate(tage)`, `localDateTime(minuten)` rechnen relativ zu heute, damit Tests nicht von einem festen Datum abhängen.
- Selektoren über Rollen und Beschriftungen (`getByRole`, `getByLabel`), sichtbare Texte deutsch; keine CSS-Klassen und keine festen Wartezeiten (`waitForTimeout`), stattdessen `expect(…)` auf den erwarteten Zustand.
- Tests müssen mehrfach gegen dieselbe Instanz laufen können: Namen mit `Date.now()` eindeutig machen und angelegte Daten wenn möglich wieder entfernen. Sie dürfen sich nicht auf die Reihenfolge der Dateien verlassen.
- Neue Testdateien unten in der Liste beschreiben.

### Testdateien

Die Specs liegen unter `src/` des jeweiligen `*-e2e`-Projekts (siehe Tabelle oben).

- `incident-report.e2e.ts` (`incidents-e2e`): Der Gruppenführer der Abteilung Musterstadt legt einen Einsatz an, teilt drei Personen auf einmal auf ein Fahrzeug ein (eine unter Atemschutz; die vorgeschlagenen Atemschutzgeräte werden übernommen), bestätigt das Ende, füllt Lage, Verlauf und Statistik aus und meldet fertig. Der Kommandant gibt zurück, der Gruppenführer ergänzt die Ursache und meldet erneut, der Kommandant gibt den Bericht und dann den Einsatz frei. Danach ist der Bericht für den Gruppenführer gesperrt.
- `organization.e2e.ts` (`masterdata-e2e`): Der Administrator legt eine Führungseinheit mit Wache und Fahrzeug an, ändert sie, versucht sie mit Wache zu löschen (abgelehnt) und löscht dann Fahrzeug, Wache und Einheit.
- `persons.e2e.ts` (`masterdata-e2e`): Der Kommandant legt eine Person in Probezeit an, pflegt Stammdaten, trägt einen bestandenen Lehrgang ein (Qualifikation entsteht), nimmt vorzeitig mit Begründung endgültig auf, befördert, trägt ein Amt ein, ergänzt eine zweite Abteilung und erfasst den Austritt.
- `masterdata.e2e.ts` (`masterdata-e2e`): Fahrzeuge, Lehrgangsplanung (Kandidat vormerken) und Kataloge (Eintrag anlegen und deaktivieren).
- `incident-admin.e2e.ts` (`incidents-e2e`): Der Kommandant nutzt Offene Berichte, Entschädigung, EvD-Dienst (Dienst anlegen und löschen), Jahresstatistik (Wert korrigieren und Korrektur entfernen) und die Einstellungen.
- `impersonation.e2e.ts` (`core-e2e`): Der Administrator meldet sich als Gruppenführer an, sieht den Hinweis und das eingeschränkte Menü und kehrt zurück; das Audit-Log enthält das Ende.
- `roles.e2e.ts` (`core-e2e`): Der Administrator stellt für eine Rolle ein, ob eine Berechtigung im zugewiesenen Bereich oder in allen Abteilungen gilt, und setzt die Standardrolle auf die Vorlage zurück.
- `training.e2e.ts` (`training-e2e`): Der Kommandant plant einen laufenden Dienst für die Abteilung Musterstadt (Reiter „Geräte“ des Moduls Geräte), der Gruppenführer trägt sich über den Code des QR-Codes ein, der Kommandant ergänzt die Anwesenheit, speichert, schließt den Dienst ab, öffnet ihn aus Monats- und Wochenkalender und öffnet die Dienstbeteiligung.
- `respiratory-protection.e2e.ts` (`respiratory-protection-e2e`): Der Atemschutzgerätewart filtert die Tauglichkeit nach Rot, öffnet eine Person, trägt im Reiter „Atemschutz“ eine Unterweisung ein und erfasst in der Schnellerfassung eine Belastungsübung für zwei Geräteträger.
- `compensation.e2e.ts` (`compensation-e2e`): Die Verwaltung/Kasse erfasst einen Posten von Hand, legt einen Lauf an, sieht Personen, Posten und Hinweise, löscht den Entwurf und den Posten wieder und erzeugt die Funktionspauschalen.
- `cost-recovery.e2e.ts` (`cost-recovery-e2e`): Der Kommandant beurteilt einen zur Abrechnung freigegebenen Einsatz beim Erstellen des Bescheids als kostenpflichtig (Begründung), ergänzt Material, gibt ihn zur Prüfung, erlässt ihn und hebt ihn wieder auf.
- `equipment.e2e.ts` (`equipment-e2e`): Der Gerätewart prüft einen Pressluftatmer der Abteilung Musterstadt mit Checkliste und hängt das Prüfprotokoll schon im Dialog an, der Gruppenführer meldet über die Geräteseite einen Mangel, der Gerätewart behebt ihn; fällige Prüfungen, in der Sammelbuchung die Geräteart „Atemschutz“ mit Auswahl über das Scan-Feld, QR-Etiketten, ein PDF als Anhang einer Prüfung und eine Unterkategorie im Kategorienbaum. Zweiter Lauf: Menü „Fällige Prüfungen“, Scan auf der Geräteliste öffnet das Gerät, Sammelbuchung der Schläuche mit Standortfilter, Scan-Feld, Prüfprotokoll und Buchung. Dritter Lauf: buchbarer Standort unter „Fristen und Standorte“, Gerät mit Standort-Auswahl und Beladeplatz-Freitext, Fahrzeug einer anderen Abteilung, Sammelbuchung „Standort umbuchen“ auf den konfigurierten Namen.
- `personal.e2e.ts` (`personal-e2e`): Der Kommandant legt zwei Personen an (Geräteträger und ohne Atemschutz), sendet den persönlichen Link per E-Mail, öffnet die Kiosk-Ansicht mit Kacheln und unterer Leiste (Atemschutz, Dienste, Profil, Abmelden); ohne Atemschutzqualifikation entfallen Reiter und Kachel.
- `promotions.e2e.ts` (`promotions-e2e`): Der Kommandant prüft die Vorschau mit Erklärung, legt eine Beförderungsliste an, entscheidet einen Eintrag mit Kommentar, beschließt, lädt die Urkunden, öffnet wieder und löscht; Regeln in Worten.
- `self-service.e2e.ts` (`core-e2e`): Ein Mitglied öffnet „Mein Bereich“, ändert die Mobilnummer (und zurück), entschuldigt sich für den nächsten Dienst und nimmt es zurück, sucht ein Gerät für eine Mangelmeldung.
- `mp-feuer.e2e.ts` (`mp-feuer-e2e`): Der Kommandant lädt eine erfundene Transferdatei hoch, ordnet das Archiv der Abteilung Weidenhain zu, übernimmt Einsätze „erst ab“ einem Datum, macht den Probelauf, ordnet ein unbekanntes Stichwort zu, übernimmt und sieht Ergebnis, CSV-Bericht und Verlauf; nur der Einsatz ab dem Datum ist übernommen.
- `backup.e2e.ts` (`backup-e2e`): Der Administrator stellt Ziel und Passphrase ein (Ziel prüfen), sichert jetzt, prüft die Sicherung mit Wiederherstellungstest, geht den Assistenten „Wiederherstellen“ bis zur Bestätigung durch (falsche und richtige Passphrase, Name der Feuerwehr; ohne Einspielen, das endet mit einem Neustart), lädt die Sicherung herunter und löscht sie.
- `imports.e2e.ts` (`forga-e2e`): Der Gerätewart importiert Inventar aus CSV (eine Spalte von Hand zugeordnet, Vorschau, Import) und aktualisiert es aus Excel; die Verwaltung/Kasse importiert den EvD-Dienst aus einer iCal-Datei und von einer Kalenderadresse, die der Test selbst ausliefert.
- `privacy.e2e.ts` (`privacy-e2e`): Datenschutzhinweis ohne Anmeldung (Link auf der Anmeldeseite); Modul Datenschutz mit Auskunft, Register und Leselog; Sicherheit und Aufbewahrung in den Core-Einstellungen.
- `retention.e2e.ts` (`privacy-e2e`): Der Kommandant markiert einen 32 Jahre alten Einsatz „30 Jahre aufbewahren (Sonderfall)“, der Administrator stellt für Einsätze mit Besonderheiten 30 Jahre, anonymisieren und „Sonderfall prüfen“ ein, wendet die Fristen an, findet den Fall in der Aussonderung mit diesem Grund und lässt ihn anonymisieren; die Regeln werden danach zurückgesetzt.
- `lists-audit.e2e.ts` (`core-e2e`): Der Kommandant erstellt die Telefonliste der Führungskräfte mit Zweck (Vorschau, PDF, Excel), der Administrator findet die Exporte im Audit-Log über Aktion und Benutzer in lesbarem Text; Code-Suche (unbekannter Code, Barcode öffnet das Gerät) und globale Suche nach einer Person.
- `security.e2e.ts` (`core-e2e`): Der Administrator legt einen Atemschutzgerätewart an (häufiges Passwort und Benutzername als Passwort abgelehnt), der Benutzer richtet beim Öffnen der Untersuchungen den zweiten Faktor im Dialog ein (QR-Code, Geheimnis, Code im Test berechnet), sieht „Bestätigt bis“, beendet und bestätigt erneut; Kennzeichen „zweiter Faktor“ an der Rolle; der Administrator setzt den Faktor zurück (Sitzung endet) und sperrt den Benutzer. API-Token mit Empfänger, Zweck, Bereich, Aufruf und Widerruf; angemeldete Geräte (anderes Gerät abmelden) und Abmeldung bei Inaktivität.
- `modules.e2e.ts` (`core-e2e`): Einrichtungsliste der Startseite (über die Überschrift ein- und ausklappbar), Modul Beförderungen aus- und wieder einschalten (Menü und Schnittstelle), Einstellungsseite eines Moduls von seiner Karte öffnen.
- `shell.e2e.ts` (`shell-e2e`): „Passwort vergessen?“, Seite zum Zurücksetzen (ungültiger Link), globale Suche, Datenschutz-Prüfung, Vollexport, Wappen und Einwohnerzahl in den Einstellungen, Reiter „Anmeldung“ (OIDC).
- `clothing.e2e.ts` (`clothing-e2e`): Der Kleiderwart legt einen Artikel mit Größen und Prüfintervall an, erfasst ein Stück, gibt es an ein Mitglied aus (das es in „Mein Bereich“ sieht), nimmt es zur Wäsche zurück, erfasst die Wäsche, prüft es nicht bestanden und dann bestanden, sondert es aus und deaktiviert den Artikel; Zugang an Verbrauchsartikeln im Bestand.
- `duty-officer.e2e.ts` (`duty-officer-e2e`): Der Kommandant legt drei EvD-Dienstarten mit den drei Zählweisen (volle Tage, angefangene Tage, Tage mit Dienst um 00:00 Uhr) an, trägt je einen Dienst ein und sieht Tage und Betrag, die Verwaltung/Kasse findet die Posten; Dienste und Arten werden wieder entfernt. Ein Dienst aus einer Kalenderdatei (.ics) über den Import. Ein neuer Einsatz bekommt den EvD-Bericht des diensthabenden EvD, der ihn über die Karte der Einsatzseite öffnet; „Kein EvD bei diesem Einsatz“ und „EvD-Bericht anlegen“.
- `info-terminal.e2e.ts` (`info-terminal-e2e`): Der Abteilungskommandant legt ein Infoterminal an und öffnet den Link wie ein Tablet. Mitglieder tragen sich in den Bericht eines laufenden Einsatzes ein (Fahrzeug mit Funkrufname, Bereitschaft) und in einen laufenden Dienst; ein späterer Dienst ist noch ausgegraut; bestätigt der Verfasser inzwischen ein frühes Ende, lehnt das Terminal ab („Das Eintragen ist geschlossen.“). Führerschein-Selbstkontrolle: Modus „zusätzlich regelmäßig“ mit Selbstkontrolle einschalten, Barcode-Aufkleber bei einer Kontrolle im Original, Scan und Selbsterklärung am Terminal, unbekannter Aufkleber; die Einstellung wird danach zurückgesetzt.
- `driver-licenses.e2e.ts` (`masterdata-e2e`): Der Abteilungskommandant kontrolliert den Führerschein eines Mitglieds im Original (Klassen mit Befristung, als Datum eingetippt), fordert die erneute Vorlage an, findet die Aufgabe auf der Startseite und den Stand in der Liste, lädt den Nachweis für die Gemeinde als PDF und Excel; das Mitglied sieht „Mein Führerschein“; die Anforderung wird zurückgenommen.
- `statistics-lists.e2e.ts` (`incidents-e2e`): Die Verwaltung/Kasse öffnet die Jahresstatistik (Werte, Plausibilitätsprüfung, Vorjahr) und lädt die Landesvorlage; der Lehrgangsverantwortliche zeigt „Lehrgänge im Jahr“ (Excel) und die Qualifikationsübersicht (PDF).
- `vehicles-equipment.e2e.ts` (`forga-e2e`): Der Gerätewart sucht ein Fahrzeug nach dem Funkrufnamen (mit Wache und Kennzeichen), erfasst ein Gerät auf diesem Fahrzeug (Auswahl mit Funkrufname und Abteilung, Standort mit Funkrufname und Beladeplatz) und sondert es aus.
- Jeder Lauf legt einen Einsatz mit der Leitstellennummer `E2E-<Zeitstempel>` an. Personen aus früheren Läufen erzeugen Doppelungswarnungen, die der Test begründet.

## Projektverweise

`pnpm run build` (und damit CI) schlägt fehl, wenn die TypeScript-Projektverweise nicht zu den Abhängigkeiten in den `package.json`-Dateien passen (Meldung „The workspace is out of sync“). Dann `pnpm exec nx sync` ausführen und die geänderten `tsconfig`-Dateien mit committen.

## Migrationen

Das Schema liegt in `rust/crates/forga-core/migrations` (`0001_baseline.sql`, danach `0002_…`) und gehört dem Rust-Server. Der Migrator (`forga_core::migrate`) spielt die Dateien beim Start ein und führt die Versionen mit Prüfsumme in `public.forga_schema_migrations` (Ablauf und Fehlercodes: [Architektur](architektur.md)).

1. Eine Schemaänderung ist eine neue Datei `NNNN_name.sql`, von Hand geschrieben, und ein Eintrag in `MIGRATIONS` (`migrate.rs`).
2. `0001` und jede ausgelieferte Datei werden nie geändert: Der Migrator bricht bei einer abweichenden Prüfsumme ab (`migration.checksumMismatch`).
3. Jede Datei läuft in einer eigenen Transaktion. Datenänderungen ohne Schemaänderung (Werte bereinigen) sind ebenfalls eine Datei.
4. Der Server sagt beim Start, was er getan hat (`schema ready`, `kind`, `version`, `applied`). `forga-server migrate` (oder `FORGA_MIGRATE_ONLY=1`) migriert nur und beendet sich; es braucht nur `DATABASE_URL`.
5. Entwicklungsdatenbank zurücksetzen: `docker compose -f docker/compose.dev.yml down -v`, wieder starten, Server starten (er baut das Schema), `pnpm run seed`.
6. Die Integrationstests setzen die Testdatenbank vor jeder Datei zurück und lassen den Migrator das Schema bauen; sie prüfen damit jede neue Datei.
7. Die Rolle der Anwendung (`forga_app`, Besitzerin der Datenbank, kein Superuser) prüft `tools/migrate-app-role-check.sh` in der CI.
8. `tools/schema-diff.sh <struktur.sql>` vergleicht die Struktur einer Datenbank (`pg_dump --schema-only`, z. B. der Produktion) mit dem, was der Migrator auf einer leeren Datenbank anlegt; der Unterschied muss leer sein.

## CI

`.github/workflows/ci.yml` läuft bei jedem Push auf `main` und bei Pull Requests in zwei Jobs ohne Nx Cloud (`NX_NO_CLOUD=true`).

Job `pruefen`:

1. Lint und Modulgrenzen
2. `nx affected` für Typprüfung und Unit-Tests, danach `nx run-many -t build`
3. Typprüfung der Quellen auf Workspace-Ebene (`tools/typecheck-sources.mjs`)
4. Docker-Image über das Nx-Ziel `@forga/image:docker:build` (Konfiguration `ci`). Veröffentlichen nach `main` bleibt in `.github/workflows/image.yml`.

Job `rust` (Service `postgres:17`, PostgreSQL-17-Client, Playwright):

1. Rust-Binär bauen (`cargo build --release --locked`) und `cargo test`
2. Migrator mit der Betriebsrolle `forga_app` (`tools/migrate-app-role-check.sh`)
3. Alle Integrationstests (`pnpm run integration`) gegen das Binär
4. Frontends bauen und alle E2E-Projekte gegen das Binär

Details zu den E2E-Tests stehen unter [E2E-Tests – CI](#ci). Lokal: `pnpm exec nx run @forga/image:"docker:build"`.

## Release

Nx Release legt die feste Semver-Version für den Workspace fest, schreibt den Changelog, erstellt Commit und Git-Tag `vX.Y.Z`. Veröffentlicht wird nichts aus Nx Release selbst: `--skip-publish` schaltet das aus, das Image entsteht im Workflow `.github/workflows/release.yml` beim Push des Tags. Private Workspace-Pakete werden nicht nach npm veröffentlicht.

1. Trockenlauf: `pnpm exec nx release --dry-run --first-release --yes --specifier=X.Y.Z` (beim ersten Release) bzw. `pnpm exec nx release --dry-run --yes`.
2. Release ausführen: `pnpm exec nx release --first-release --skip-publish --specifier=X.Y.Z` bzw. `pnpm exec nx release --skip-publish --specifier=X.Y.Z` (`--yes` geht hier nicht, es schließt `--skip-publish` aus).
3. Commit und Tag hochladen: `git push origin main vX.Y.Z`.

Der Workflow prüft, dass der Tag zur Version in `docker/package.json` passt (Nx Release hält sie fest) und auf `main` liegt, baut das Image aus `docker/Dockerfile` und veröffentlicht es als `ghcr.io/stixx200/f.orga:X.Y.Z`. Lokal ist kein Login bei der Registry nötig. Fortlaufende Tags `:main` / `:<Commit>` kommen weiter aus `.github/workflows/image.yml`, siehe [Betrieb](betrieb.md).

## Neues Modul anlegen

Beispiel-ID `<m>`: englisch, Kleinbuchstaben, Bindestriche erlaubt.

1. **Contracts:** `pnpm exec nx g @nx/js:library modules/<m>/<m>-contracts --bundler=tsc --linter=none --unitTestRunner=none`, danach `vitest.config.mts` (mit `baseVitestConfig` aus `tools/vitest-base.mts`) und `tsconfig.spec.json` nach dem Muster der vorhandenen Module anlegen.
 - Das Manifest heißt `<M>_MANIFEST`.
 - Name, Berechtigungen und Navigation brauchen `{ de, en }`.
2. **Backend:** Crate `rust/crates/forga-module-<m>` nach dem Muster eines vorhandenen Moduls (zum Beispiel `forga-module-personal`).
 - In `rust/Cargo.toml` unter `members` und in `rust/apps/forga-server/Cargo.toml` als Abhängigkeit eintragen.
 - `routes(auth)` liefert den Router unter `/api/<m>/…`; `forga-server` (`main.rs`) hängt ihn ein und ruft die `register_*`-Funktionen des Moduls (Ereignisse, Hintergrundaufgaben, Personendaten, Historie, Listen, Suche).
 - Berechtigungen, Rollenvorlagen und Modultabelle stehen in `rust/crates/forga-core/src/` (`permissions_catalog.json`, `role_templates.json`, `module_role_grants.json`, `modules_api.rs`); die Navigation erzeugt `pnpm exec tsx --conditions=@forga/source --tsconfig tools/tsconfig.json rust/tools/export-navigation.mts` aus den Contracts.
 - Das Datenbankschema heißt wie die Modul-ID, mit `_` statt `-`, und kommt mit einer neuen Migrationsdatei ([Migrationen](#migrationen)).
 - Integrationstests in `apps/server/src/<m>.integration.ts`.
3. **Frontend:** `pnpm exec nx g @nx/react:provider modules/<m>/<m>-web --bundler=vite --consumer=shell`.
 - In `vite.config.mts` nach dem Muster der vorhandenen Module `base: '/modules/<m>/'` setzen, `./Module` exponieren und `SHARED` aus `tools/federation.mts` verwenden.
 - `src/module.tsx` exportiert `defineWebModule({ routes, translations: { de, en } })`.
 - Den Port in `MODULE_PORTS` eintragen.
4. **Tags:** In jedem neuen Projekt `scope:module-<m>` und `type:contracts|web` setzen.
5. **Abhängigkeiten:** Abhängigkeiten zwischen Workspace-Paketen in der jeweiligen `package.json` eintragen, danach `pnpm install` und `pnpm exec nx sync` ausführen.

## Exportprofile für ein Modul

Ein Modul, dessen Export die Verwaltung einstellen soll, wird Verbraucher der Engine (Beschreibung in der [Architektur](architektur.md#exportprofile)). Beispiele sind der Auszahlungsexport in `rust/crates/forga-module-compensation/src/payout_export.rs` und die Übergabe an die Kämmerei in `rust/crates/forga-module-cost-recovery/src/handover.rs` (Oberfläche: `ExportProfilesPanel.tsx` in den Einstellungen und `HandoverExportDialog.tsx` in der Bescheidliste).

1. **Quellen und Vorgabe** im Core festlegen (damit die Prüfung der Einstellungen sie kennt): `&[SourceDef]` mit `data(…)` und `template(…)`, die erlaubten Schlüssel der Zuordnung und das Vorgabeprofil in `settings_defaults.rs`; die Prüfung des Abschnitts ruft `export_profiles::validate_profiles` und prüft die eigenen `options`, die Vorgabe `exportProfiles` kommt in die Standardwerte des Abschnitts.
2. **Contracts:** `ExportProfile.extend({ options })`, die Quellen als `ExportSourceInfo[]`, Platzhalter, Vorgabeprofil und das Feld `exportProfiles` im Einstellungsschema des Moduls; Quellen und Vorgabe müssen zu Rust passen (ein Integrationstest vergleicht die Vorgabe mit der Antwort des Servers).
3. **Zeilen:** Eine Funktion baut `Vec<Row>` (`cells` für Datenquellen, `placeholders`, `lookup`); Summen und Rundung kommen aus derselben Funktion wie bei anderen Ausgaben des Moduls. Die Engine liefert mit `render_file` Bytes, Content-Type und Dateiendung.
4. **Endpunkte:** Datei, Vorschau (JSON mit `ExportPreview`) und, für die Einstellungen, die Vorschau eines ungespeicherten Profils; Rechte und Step-up wie bei den übrigen Ausgaben des Moduls, Audit ohne personenbezogene Daten.
5. **Oberfläche:** In der Einstellungsseite `ExportProfileEditor` einbinden (Quellen mit übersetzten Namen, Platzhalter, Zuordnungsschlüssel, `defaults`, `renderOptions`, `preview`), im Export-Menü die Profile anbieten (`compensation-web/src/pages/ExportProfilesPanel.tsx` und `PayoutExportDialog.tsx`).
6. **Quellen:** `data` ist Freitext (CSV-Formelschutz), `verbatim` wird unverändert geschrieben (Konten, Nummern), `template` ist der Text der Spalte; Platzhalter der Vorlagen werden bei der Prüfung der Einstellungen gegen die Liste des Verbrauchers geprüft. Vorschauen mit echten Daten brauchen dieselben Rechte und denselben Step-up wie die Datei und werden protokolliert; die Vorschau ungespeicherter Profile verwendet nur erfundene Zeilen.
7. **Tests:** Die Engine hat eigene Tests (`export_profiles.rs`); der Verbraucher prüft Kopfzeile und eine Datenzeile des Vorgabeprofils, Rechte, Audit und die Prüfung der Einstellungen.

## Konventionen

- **Sprache des Codes:** Englisch. Das gilt für Bezeichner, Kommentare, Datei- und Ordnernamen, API-Pfade, Datenbank-Schemas und -Tabellen, Berechtigungs-IDs und Testnamen. Die Zuordnung zu den deutschen Fachbegriffen steht im [Glossar](glossar.md).
- **Oberfläche:** zweisprachig. Jede sichtbare Zeichenkette läuft über einen Übersetzungsschlüssel mit Einträgen für `de` und `en`.
 - Module legen ihre Texte in `translations` ab, gemeinsame Texte liegen im Namespace `common` des `web-sdk`.
 - Texte vom Server sind `LocalizedText`.
 - Neue Fehlercodes des Servers bekommen einen Eintrag unter `errors.<code>` in `common`.
- **Importe:** Die `*-contracts`-Bibliotheken sind ESM mit `moduleResolution: nodenext`. Relative Importe enden deshalb auf `.js`.
- **Modulgrenzen:** Module importieren voneinander nur `-contracts`-Pakete.
- **Dokumentation:** Deutsch. Sie beschreibt immer den aktuellen Stand.
