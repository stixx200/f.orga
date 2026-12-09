# Ablauf: von der Jugendfeuerwehr in die Einsatzabteilung

Dieses Dokument beschreibt, wie f.orga den Weg eines Jugendlichen abbildet: Eintritt in die Jugendfeuerwehr, Grundausbildung
in der Einsatzabteilung ab 17 Jahren (parallel zur Jugendfeuerwehr) und Übernahme mit 18 Jahren. Die Bedienung Schritt für Schritt
gehört in das [GitHub-Wiki](https://github.com/stixx200/f.orga/wiki); hier steht, was das System dabei speichert und prüft.

## Kurzantwort: Gibt es die Person mehrfach?

Nein. Es gibt genau **einen** Personendatensatz (`masterdata.person`) von der ersten Aufnahme bis zum Austritt. Die Zugehörigkeit zu
Abteilungen steht in Mitgliedschaften (`masterdata.membership`: Abteilung, von, bis, `primary`). Eine Person hat jederzeit höchstens
**eine Stammabteilung** (`primary`) und beliebig viele **zusätzliche** Mitgliedschaften. Qualifikationen, Dienstgrade, Lehrgänge,
Dienstteilnahmen und Atemschutz-Nachweise hängen an der Person und gehen bei keinem Wechsel verloren.

## Das Modell

| Begriff | Bedeutung |
| --- | --- |
| Stammabteilung (`primary`) | Die eine Abteilung, zu der die Person „gehört“. Der **Status** der Person richtet sich nach ihrem Typ: Jugendfeuerwehr → `youth`, Einsatzabteilung → `probation`/`active`/`passive`, Altersabteilung → `veterans` (`STATUSES_BY_DEPARTMENT_TYPE`). |
| Zusätzliche Mitgliedschaft | Weitere Abteilung mit eigenem Zeitraum, ohne den Status zu ändern. Sichtbar für Dienste, Berichte und Personensuche dieser Abteilung. |
| Übernahme in die Einsatzabteilung | Eigener Vorgang (`POST /api/masterdata/persons/{id}/transfer-to-operational`): beendet die Jugend-Mitgliedschaft, macht die Einsatzabteilung zur Stammabteilung und setzt Status und Probezeit. |
| Austritt | Beendet **alle** Mitgliedschaften und setzt `left`. Er ist der Abschied aus der Feuerwehr, **nicht** der Wechsel in die Einsatzabteilung. |

Einstellungen (`masterdata.membership`, Vorlage Baden-Württemberg, mit der Satzung abgleichen): `minimumAgeYouth` 10,
`minimumAgeOperational` 17, `minimumAgeIncidents` 18, `youthEndAge` 18, `probationMonths` 12, `probationQualifications`
(z. B. `truppmann-1`).

## Der Ablauf

### 1. Eintritt in die Jugendfeuerwehr (ab 10 Jahren)

Person anlegen mit Stammabteilung = Jugendfeuerwehr, Status `youth`. Das Mindestalter `minimumAgeYouth` wird geprüft
(`masterdata.belowMinimumAgeYouth`). Das Geburtsdatum ist wichtig: Alle Altersfristen und Erinnerungen rechnen damit.

### 2. Mit 17: Grundausbildung in der Einsatzabteilung, Jugendfeuerwehr läuft weiter

1. In der Abteilung (Organisation → Abteilung → Mitglieder) die Person **zusätzlich aufnehmen**, Beginn = Tag, ab dem sie in der
   Einsatzabteilung ausgebildet wird (frühestens der 17. Geburtstag, sonst `masterdata.belowMinimumAge`). Dafür braucht der
   Benutzer `masterdata.persons.write` für die Einsatzabteilung.
2. Die Jugendfeuerwehr bleibt **Stammabteilung**, der Status bleibt `youth`. Die Person zählt in Personalstärke und Statistik weiter
   nur einmal (je Stammabteilung).
3. Dienste der Einsatzabteilung (Truppmann-Ausbildung, Übungen) können die Person als Teilnehmer führen, weil sie dort Mitglied ist.
   Lehrgänge wie „Truppmann Teil 1“ erlauben im Lehrgangskatalog ausdrücklich auch den Status `youth` (`allowedStatuses`).
   Dienste beider Abteilungen zählen für die Dienstbeteiligung der Person.
4. **Einsätze:** Ein Einsatzbericht nimmt Personen erst ab `minimumAgeIncidents` (18) auf. Bis dahin ist die Person in der
   Einsatzabteilung nur in der Ausbildung geführt, nicht im Einsatz. Die Tageszusammenfassung erinnert am 18. Geburtstag daran
   („Mindestalter Einsatzdienst“), solange der Status `probation` oder `active` ist.

Atemschutz: Die Eignung und der Atemschutz-Status hängen an der Person, nicht an der Abteilung. Unter 18 Jahren gilt für den
Einsatz die Altersgrenze oben; Ausbildung und Übungen sind unabhängig davon möglich, soweit Satzung und Feuerwehrverordnung es erlauben.

### 3. Mit 18: Übernahme in die Einsatzabteilung

Im Personendatensatz die Schaltfläche **Übernahme in Einsatzabteilung** (nur bei Status `youth`) mit Zielabteilung, Übernahmetag
(ab dem 17. Geburtstag; nicht in der Zukunft, `masterdata.transferInFuture`) und Probezeit:

- **Regulär:** `probationMonths` (12), Ende am Vortag des Jahrestags.
- **Verkürzt oder entfallen:** mit Begründung (`masterdata.probationReasonRequired`), die in die Bemerkung kommt. Üblich, wenn die
  Grundausbildung schon in der Jugendfeuerwehr oder parallel erfolgte. Ohne Probezeit ist die Person sofort `active` und aufgenommen.
- Optional das Beschlussdatum (z. B. Feuerwehrausschuss, Einstellung `admissionDecidedBy`).

Was das System dabei tut:

- Die Jugend-Mitgliedschaft endet am **Vortag** des Übernahmetags und bleibt bis dahin Stammabteilung.
- Die Einsatzabteilung wird ab dem Übernahmetag Stammabteilung. Gab es dort schon eine zusätzliche Mitgliedschaft aus Schritt 2,
  endet diese am Vortag und die neue beginnt am Übernahmetag; die Zeit der Ausbildung bleibt in der Historie sichtbar.
- Der Status wechselt von `youth` auf `probation` oder `active`.
- Alles landet in der Historie der Person (`masterdata.membership`, Person) und im Zugriffsprotokoll.
- Der Benutzer braucht `masterdata.persons.write` für Jugend- **und** Einsatzabteilung (sonst `auth.forbidden`); der Übernahmetag muss
  nach dem Beginn der endenden Mitgliedschaft liegen (`masterdata.transferBeforeMembership`).

Der Eintrag „Ende Jugendfeuerwehr (18)“ in der Tageszusammenfassung (90 Tage Vorlauf) und die Liste „Altersgrenzen“
(`masterdata.age-limits`, Zweck „Planung der Übertritte“) zeigen rechtzeitig, wer ansteht.

### 4. Danach

Die Person ist normales Mitglied der Einsatzabteilung. Die Jugend-Mitgliedschaft bleibt als beendeter Eintrag erhalten (Dienstjahre,
Statistik „Jugendfeuerwehr“, Ehrungen). Erst ein späterer **Austritt** oder die Übernahme in die Altersabteilung beendet die
Einsatzabteilung.

## Fallstricke

- **Nicht „Austritt“ verwenden**, um die Jugendfeuerwehr zu verlassen. Der Austritt beendet alle Mitgliedschaften und setzt `left`.
  Der Wechsel läuft ausschließlich über die Übernahme.
- **Status nicht von Hand auf `probation` setzen**, solange die Stammabteilung die Jugendfeuerwehr ist: Der Status muss zum Typ der
  Stammabteilung passen (`masterdata.statusDoesNotFitDepartment`), der einfache Statuswechsel lehnt den Weg aus `youth` ab
  (`masterdata.useTransfer`).
- **Übernahme nicht im Voraus erfassen.** Sie wirkt sofort; das Datum liegt höchstens heute.
- **Import aus MP-Feuer:** Eine Person, die in mehreren Abteilungsarchiven steht (Jugend und Einsatzabteilung), wird zu **einer** Person mit
  einer Mitgliedschaft je Abteilung (Zeile `additionalMembership`). Ein vertauschter Name oder abweichendes Geburtsdatum in einem Archiv
  kann zu einer zweiten Person führen; sie ist als Dublette zu prüfen und zusammenzuführen (Mitgliedschaft auf die richtige Person
  verschieben, Dublette löschen). Siehe [parallelbetrieb-mp-feuer.md](parallelbetrieb-mp-feuer.md).
- **Probezeit und Grundausbildung:** Die Einstellung `probationQualifications` (z. B. `truppmann-1`) macht die endgültige Aufnahme
  begründungspflichtig, solange der Lehrgang fehlt.

## Verweise

- Datenmodell und Prüfungen: [architektur.md](architektur.md), Abschnitt Stammdaten → Personen (Mitgliedschaften, Status, Übernahmen).
- Endpunkte: [schnittstellen.md](schnittstellen.md).
- Begriffe: [glossar.md](glossar.md) (Übernahme in Einsatzabteilung, Abteilungstypen).
