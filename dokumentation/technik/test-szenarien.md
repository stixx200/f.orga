# Testszenarien und Personas: Ausrüstung, Atemschutz, Kleiderkammer

Dieses Dokument beschreibt die Personas und die Szenarien, an denen die Anwendung vor Veröffentlichungen aus Sicht der Anwender geprüft wird. Es wird bei jeder Prüfung unverändert wiederverwendet (manuell oder durch einen Test-Subagenten im Browser). Die Beurteilung eines Durchlaufs steht in `local/` und folgt der [Vorlage am Ende](#vorlage-für-die-beurteilung).

Die fachlichen Grundlagen stammen aus einer Recherche. Aussagen mit Sicherheit „mittel“ oder „niedrig“ sind vor einer Umsetzung gegen den Originaltext zu prüfen (siehe [Quellen und Vorbehalte](#quellen-und-vorbehalte)).

## Rahmen

- **Instanz:** Eine lokale oder Test-Instanz mit Demodaten (`pnpm run seed`). Nie die Produktion, weil die Szenarien buchen und Prüfungen anlegen.
- **Benutzer:** Je Persona ein eigener Benutzer mit der passenden Rolle. Wo eine Rolle fehlt, ist das selbst ein Befund.
- **Bewertung:** Je Szenario zählen die Schritte (Klicks und Seitenwechsel), Fehlbedienungen, fehlende Informationen und die Frage, ob der Nachweis am Ende den Pflichtangaben entspricht.
- **Sprache:** Oberfläche auf Deutsch. Fehlende oder englische Texte sind Befunde.

## Personas

### P1 Gerätewart (Hauptperson)
Ehrenamtlich, 45 Jahre, Gruppenführer, vom Kommandanten schriftlich zum Gerätewart bestellt (befähigte Person im Sinne der Prüfgrundsätze, mindestens Lehrgang Gerätewart nach FwDV 2). Arbeitet abends nach dem Dienst oder am Wochenende, oft am Handy oder an einem geteilten PC im Feuerwehrhaus. Hat wenig Zeit und tippt ungern. Muss nachweisen können, dass jedes Gerät geprüft wurde, weil bei einem Unfall der Kommandant und er selbst haften.
**Braucht:** wenige Schritte bei Wiederholungen, Sammelbuchung per Scan oder Liste, klare Fälligkeitslisten, Listen zum Ausdrucken, einen Nachweis, den er zeigen kann.
**Ärgert sich über:** Pflichtfelder, die er nicht kennt, doppelte Eingaben, Prüfungen, die er einzeln statt gesammelt buchen muss.

### P2 Atemschutzgerätewart
Gerätewart mit Zusatzausbildung Atemschutz (Atemschutzgerätewart, Lehrgang der Landesfeuerwehrschule). Verantwortet Atemluftflaschen, Masken, Lungenautomaten und die Verwendungsnachweise. Fährt Geräte zur Zentralen Atemschutzwerkstatt (ZAW) und holt sie wieder ab. Muss belegen, wann ein Gerät zuletzt gereinigt, geprüft und benutzt wurde.
**Braucht:** Zustand „verschmutzt / gereinigt / geprüft“ je Gerät, Sperre bis zur Prüfung, Prüfung beim Rückbuchen miterfassen, Fristen der Flaschen (Festigkeitsprüfung) und Masken im Blick.

### P3 Schlauchwart
Meist derselbe Mensch wie P1 oder ein Kamerad mit der Aufgabe. Pflegt B-, C- und Saugschläuche und liefert sie an die Schlauchwerkstatt. Druckschläuche werden dort nach jeder Wäsche druckgeprüft, Saugschläuche jährlich geprüft.
**Braucht:** Schläuche in größeren Mengen buchen (Chargen oder viele Nummern per Scan), Prüfdruck und Ergebnis festhalten.

### P4 Kleiderwart
Verwaltet die Schutzkleidung (Einsatzhose, -jacke, Stiefel, Handschuhe, Helm). Bringt sie zur Wäscherei, bucht Wäsche und Imprägnierung und gibt sie wieder an die Einsatzkraft aus. Während der Wäsche erhält die Einsatzkraft Tauschkleidung. Es gibt mehrere Modelle derselben Art (zum Beispiel zwei Hosenmodelle), die man am Bild unterscheiden muss.
**Braucht:** Kleidung je Person, Wäsche und Imprägnierung auf dem Stück, Tauschkleidung, Rückgabe und Neuausgabe in wenigen Schritten, Fotos der Modelle.

### P5 Einsatzkraft
Aktive Feuerwehrfrau oder aktiver Feuerwehrmann, möchte nach dem Einsatz schnell wieder einsatzbereit sein. Sieht ihre eigene Ausrüstung und deren Stand nur dann, wenn die Berechtigung es erlaubt. Datenschutz: sie sieht nur ihre eigenen Daten.

### P6 Prüfhelfer an der Prüfstation
Kamerad, der an einem Prüftag an einer Station (Leitern, Saugschläuche, Pumpen, Leinenbeutel, Fahrzeug Licht und Signalanlage) nach Anweisung prüft. Kein Gerätewart. Hat einen PC mit f.orga, aber meist nur kurze Einweisung. Soll nur das sehen und tun, was die Station verlangt, und nach Anleitung (PDF-Ablauf oder Checkliste) prüfen.
**Braucht:** Gerät finden (Scan, Nummer, Typ), richtige Prüfart sofort angezeigt, Checkliste mit Ja/Nein und Messwerten, Hinweis, was er nicht prüfen darf (zum Beispiel Elektro oder Druckbehälter ohne Qualifikation).

### P7 Befähigte Person / Prüfer mit Zusatzqualifikation
Elektrofachkraft, PSAgA-Sachkundiger, Sachkundiger für Feuerlöscher oder ein externer Prüfer. Nur sie dürfen bestimmte Prüfarten abschließen. Das System muss die Qualifikation prüfen und den Prüfer eindeutig festhalten.

### P8 Kommandant / Verantwortlicher
Unterschreibt, dass Gerätewart und Prüfer bestellt sind, und muss bei Anfragen von Unfallkasse oder Stadt nachweisen können, dass geprüft wurde. Braucht eine Übersicht: Was ist überfällig? Was ist gesperrt? Welche Fahrzeuge haben welche Fristen?

### P9 Stadt / Kämmerei (nur über Listen)
Verlangt zur Inventur Bestandslisten nach Standort und Wert, Anlagennummern der Kommune und Abgänge mit Begründung (Inventur nach GemHVO BW § 38). Nutzt die Anwendung nicht selbst, sondern erhält Listen vom Gerätewart.

## Szenarien

Jedes Szenario nennt Ausgangslage, Aufgabe, gewünschten Ablauf und Abnahmekriterien. „Aufwand“ heißt: Anzahl der Schritte, die ein geübter Gerätewart braucht.

### S1 Atemschutz und Schläuche: verschmutzt, Werkstatt, zurück ins Lager
**Personas:** P1, P2, P3. **Ort:** Feuerwehrhaus, danach ZAW und Schlauchwerkstatt.

**Ausgangslage:** Nach Einsatz oder Übung sind zehn Atemluftflaschen, acht Masken und sechs Schläuche benutzt. Sie stehen im Lager „Gesamtlager“.

**Aufgaben:**
1. Alle benutzten Geräte ins „Gesamtlager verschmutzt“ buchen. Ein Gerät fehlt oder wurde schon umgebucht (Fehlerfall).
2. Die Geräte fahren zur Atemschutz- und zur Schlauchwerkstatt. Der Gerätewart sieht, welche Geräte dort sind und welche noch im Haus.
3. Die Geräte kommen gereinigt und geprüft zurück. Sie werden wieder ins „Gesamtlager“ (unverschmutzt) gebucht. Bei einigen Geräten liegt ein Prüfergebnis der Werkstatt vor, das miterfasst werden muss (Flasche: Festigkeitsprüfung fällig, Schlauch: Druckprüfung mit Prüfdruck und Ergebnis, Maske: Dichtprüfung).
4. Eine Flasche fällt bei der Prüfung durch. Sie wird gesperrt und ausgesondert.

**Gewünschter Ablauf:** Eine Sammelbuchung mit Scan oder Auswahl nach Gerätetyp. Die Zielbuchung und die Prüfung stehen in derselben Maske. Bei Geräten ohne fällige Prüfung ist keine Prüfung abzufragen. Gemischte Gerätetypen (Flaschen, Masken, Schläuche) lassen sich in einer Buchung erfassen.

**Abnahmekriterien:**
- Verschmutzt und unverschmutzt unterscheidet das System sichtbar (Filter, Status, Lagerbestand).
- Ein Gerät im Lager „verschmutzt“ ist nicht als einsatzbereit zu führen. Eine Flasche mit abgelaufener Frist ist nicht füllbar.
- Die Prüfart ist wählbar, wenn die gewählten Geräte mehrere haben. Das Ergebnis ist nicht vorbelegt.
- Der Nachweis enthält Gerät, Prüfart, Datum, nächstes Datum, Ergebnis, Messwert und Prüfer.
- Fehlerfälle (Gerät nicht gefunden, schon im Zielort, Prüfung unvollständig) sind verständlich benannt, ohne dass die gesamte Buchung verloren geht. Nicht gefundene Scans geben einen hörbaren Hinweis.
- Aufwand: höchstens ein Dialog für alle Geräte einer Art, höchstens zwei Buchungen je Richtung.

### S2 Kleidung waschen, imprägnieren, wieder ausgeben
**Personas:** P4, P5. **Ort:** Kleiderkammer.

**Ausgangslage:** Zwei Einsatzhosen sind nach dem Einsatz kontaminiert, drei Jacken sind jährlich zum Waschen fällig. Die Wäscherei holt die Stücke ab.

**Aufgaben:**
1. Fällige und kontaminierte Stücke finden. Die Einsatzkraft erhält Tauschkleidung.
2. Die Stücke zur Wäscherei geben (Rückgabe mit Ziel „Wäsche“). Die Einsatzkraft bekommt gleichzeitig ein Tauschstück ausgegeben.
3. Nach der Rückkehr Wäsche (und gegebenenfalls Imprägnierung) auf das Stück buchen. Das Datum der nächsten Imprägnierung stimmt.
4. Das Stück wieder an dieselbe Einsatzkraft ausgeben, das Tauschstück zurücknehmen.
5. Zwei Modelle derselben Hose haben eigene Fotos. Die Liste und die Seite des Stücks zeigen das passende Modell.

**Abnahmekriterien:**
- Wäsche und Imprägnierung stehen auf dem einzelnen Stück, mit Datum und Zähler.
- Während der Wäsche ist klar, wer Tauschkleidung hat, und die Rückgabe der Tauschkleidung ist ein eigener, einfacher Schritt.
- Die Einsatzkraft sieht nur ihre eigene Kleidung.
- Das Bild des Stücks hat Vorrang vor dem Bild des Artikels. Fehlt es, steht der Artikel-Hinweis.
- Aufwand: Hinbuchung höchstens drei Schritte, Rückbuchung höchstens drei Schritte.

### S3 Jährliche Geräteprüfung an Stationen
**Personas:** P1, P6, P7, P8. **Ort:** Feuerwehrhaus am Prüftag, mehrere Stationen mit je einem PC.

**Ausgangslage:** Alle Geräte nach DGUV Grundsatz 305-002 sind im Prüfjahr fällig, zum Beispiel Steckleitern (Sicht und Funktion jährlich, Belastung alle zwei Jahre), Leinenbeutel, Saugschläuche, Tauchpumpen (Elektro), Hebekissen, Fahrzeuge (Licht und Signalanlage).

**Aufgaben:**
1. Der Gerätewart legt fest, wer was prüft, und sieht, was fällig und was schon geprüft ist.
2. An der Station findet der Prüfhelfer ein Gerät (Scan oder Nummer), sieht die Anleitung (PDF oder Checkliste) und trägt das Ergebnis mit Messwerten ein.
3. Eine Elektroprüfung darf nur die Elektrofachkraft abschließen. Ein Prüfhelfer ohne Qualifikation bekommt einen klaren Hinweis.
4. Ein Gerät fällt durch. Es wird gesperrt, der Mangel beschrieben, der Kommandant sieht ihn.
5. Der Gerätewart sieht am Ende, was fehlt, und erzeugt eine Übersicht fällig/erledigt pro Station.
6. Ein Fahrzeug mit Prüfungen und Dokumenten (Prüfberichte, HU) hat eine eigene Seite.

**Abnahmekriterien:**
- Je Gerätetyp kommt die richtige Checkliste (unterschiedliche Prüfprotokolle). Ein PDF-Ablauf ist als Anleitung verfügbar.
- Der Prüfhelfer braucht wenig Rechte, sieht aber nur die für ihn sinnvollen Seiten.
- Prüfer und Zeitpunkt sind eindeutig festgehalten und lassen sich nicht still ändern. Korrektur ist nachvollziehbar.
- Pflichtangaben nach den Prüfgrundsätzen sind abgedeckt (siehe Quellen).
- Fällige Prüfungen sind nach Kategorie gruppiert und für den Gerätewart nach Station oder Fahrzeug filterbar.
- Mängel und Sperre sind im Alltag sichtbar (Liste, Fahrzeugbeladung).

### S4 Inventur und Listen
**Personas:** P1, P8, P9. **Ort:** Büro oder Feuerwehrhaus.

**Ausgangslage:** Zum Stichtag verlangt die Stadt eine Bestandsliste. Der Gerätewart will wissen, wie viele Geräte welchen Typs vorhanden sind, und eine Checkliste zum Abhaken im Haus.

**Aufgaben:**
1. Anzahl je Gerätetyp, Kategorie, Abteilung und Standort nachsehen, aus der Übersicht ohne Umweg über Excel.
2. Eine Liste filtern (zum Beispiel Abteilung X, Fahrzeug Y) und beliebig sortieren (Fahrzeug, Abteilung, Standort, Inventarnummer, Typ).
3. Die Liste als Checkliste ausdrucken oder als Datei exportieren. Sie enthält eine Spalte zum Abhaken und die Anlagennummer der Kommune.
4. Ausgesonderte Geräte und Abgänge mit Grund auflisten.
5. Beim Abhaken im Haus Abweichungen erfassen (fehlt, anderer Standort).

**Abnahmekriterien:**
- Die Zählung stimmt mit der Liste überein. Die Anzahl der Zeilen steht über jeder Tabelle.
- Filter sind voneinander abhängig (nur noch passende Auswahl) und bleiben beim Zurückgehen erhalten.
- Sortierung und Export arbeiten mit dem aktuellen Filter.
- Die Liste lässt sich auf Papier brauchbar ausdrucken (Querformat, Spaltenauswahl).

## Quellen und Vorbehalte

Die Recherche steht in `local/vorschriften-recherche.md` (nicht im Repository). Kernpunkte und Sicherheit der Aussage:

| Thema | Aussage | Sicherheit |
|---|---|---|
| Prüfgrundsatz | DGUV Grundsatz 305-002 (Prüfgrundsätze Feuerwehr) enthält die konkreten Prüfpflichten. DGUV Vorschrift 49 § 11 und DGUV Regel 105-049 verweisen darauf. | hoch |
| Prüfarten | Sichtprüfung nach Gebrauch (nicht dokumentationspflichtig), regelmäßige Prüfung durch befähigte Person (dokumentiert), außerordentliche Prüfung nach Ereignissen, bis dahin gesperrt. | hoch |
| Nachweis | Gerätenummer, Prüfart, Datum, nächstes Datum, Prüfgrundlage, Ergebnis, Messwerte, Prüfer. Aufbewahrung über die Nutzungsdauer, mindestens der letzte Nachweis. | mittel |
| Fristen | Meist 12 Monate. Leiter Belastung 24 Monate. Feuerlöscher 2 Jahre. Atemschutz: Masken und Geräte halbjährlich, Flaschen Festigkeitsprüfung 5 Jahre, Lungenautomat Grundüberholung etwa 6 Jahre. Druckschläuche: Druckprüfung nach jeder Wäsche. | mittel, aus archivierter Fassung (09/2013) |
| Fahrzeuge | DGUV Vorschrift 70/71: Sachkundigenprüfung mindestens jährlich. Sie ersetzt die HU nach § 29 StVZO nicht. | mittel |
| Schutzkleidung | Pflege und Beschaffung in DGUV Information 205-020, Hygiene in 205-035 (nicht 205-014, die behandelt die Auswahl). | mittel |
| Inventur | GemHVO BW § 38: Stichproben-, permanente und Stichtagsinventur. Wertgrenzen siehe aktuelle Vorgabe. | mittel/niedrig |

**Nicht verifiziert:** aktuelle Originaltexte von 305-002, DGUV Regel 105-049 (05/2025), FwDV 7, DGUV Regel 112-190, 112-198/199 und die Normen DIN 14811, DIN 14800 und EN 469. Keine Quelle gefunden zu einer BW-spezifischen HU-Frist für Feuerwehrfahrzeuge, zu einem Fahrzeugprüfbuch, zu einer verbindlichen Aufbewahrungsfrist in BW und zu einer Zählpflicht für Reinigungszyklen von Schutzkleidung. Eine Fachprüfung gegen die Originaltexte ersetzt dieses Dokument nicht.

**Folgerung für die Software:** Intervalle sind konfigurierbare Prüfregeln mit Herstellervorrang, mehrere Regeln je Gerät sind möglich, und die Prüferqualifikation wird geprüft.

## Vorlage für die Beurteilung

Eine Beurteilung je Durchlauf, abgelegt in `local/beurteilung-<datum>.md`:

1. **Kopf:** Datum, Stand (Commit), Instanz, Persona, getestete Szenarien.
2. **Je Szenario:** Ergebnis (geschafft / mit Hilfe / nicht geschafft), Schritte und Zeit, Stolpersteine, Fehlermeldungen im Wortlaut, fehlende Informationen.
3. **Fachabgleich:** Welche Pflichtangaben des Nachweises fehlen, welche Fristen stimmen nicht mit den Quellen überein.
4. **Befunde:** Nummeriert, mit Schwere (blockierend, störend, kosmetisch), Fundstelle (URL), Screenshot, Verbesserungsvorschlag.
5. **Gesamturteil:** Ein Absatz aus Sicht der Persona, ob sie die Anwendung im Alltag benutzen würde.
