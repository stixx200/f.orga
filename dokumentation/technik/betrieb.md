# Betrieb

## Hosting

f.orga läuft im Regelbetrieb **selbst gehostet** ([Entscheidung E7](./entscheidungen.md#e7-hosting)):

| Variante | Wann |
| --- | --- |
| Server oder NAS der Gemeinde, Docker Compose | Normalfall; Daten und Betrieb bleiben vor Ort |
| Deutscher Hoster (VPS o. Ä.), ebenfalls Compose | Wenn die Gemeinde keinen eigenen Server betreibt |
| HTTPS mit dem Compose-Profil `https` (Caddy + Let's Encrypt) | Öffentlicher Hostname, Ports 80/443 erreichbar |
| HTTPS mit eigenem Zertifikat oder Profil `https-internal` | Zertifikat der Gemeinde-IT bzw. nur internes Netz |
| Vorhandener Reverse Proxy (nginx o. Ä.) vor dem Container `forga` | TLS und Terminierung bereits vorhanden; `FORGA_TRUST_PROXY` setzen |

Sicherung (`pg_dump` / Modul Datensicherung), Updates (neues Image, Neustart) und HTTPS-Details stehen in den folgenden Abschnitten.

## Bestandteile

| Container | Inhalt |
| --- | --- |
| `forga` | Ein Rust-Prozess (`forga-server`): API unter `/api`, Shell unter `/`, Modul-Frontends unter `/modules/<id>/`; dazu die PostgreSQL-17-Clientwerkzeuge (`pg_dump`, `pg_restore`, `psql`) für die Datensicherung. Volume `forga-backups` (`/backups`) |
| `db` | PostgreSQL 17, Daten im Volume `forga-db` |
| `caddy` bzw. `caddy-internal` | optional (Profile `https`, `https-internal`): HTTPS vor f.orga, siehe [HTTPS](#https) |

So entsteht das Image aus `docker/Dockerfile` (Build-Kontext ist die Wurzel des Repositories):

1. Rust-Abhängigkeiten in einer eigenen Schicht übersetzen (cargo-chef), danach den Server `forga-server` als Release bauen. Eine Änderung am Quelltext übersetzt so nur die eigenen Crates neu.
2. Shell und Modul-Frontends mit Nx bauen (Build-Kontext inkl. `e2e/`, damit Nx die Playwright-Konfigurationen der `*-e2e`-Projekte laden kann).
3. Das Laufzeit-Image (Debian Slim, Benutzer `forga` mit UID 1000) aus Binär und Frontends zusammenstellen, mit `postgresql-client-17` von PGDG. Die Frontends liegen dort unter `/app/web/shell` und `/app/web/modules/<id>`. Der Server hört im Container auf Port 3000 (`FORGA_LISTEN`); die Gesundheitsprüfung fragt `/api/core/health`.

## Starten

```bash
cp docker/.env.example docker/.env # Passwörter setzen (POSTGRES_PASSWORD, FORGA_DB_APP_PASSWORD)
docker compose -f docker/compose.yml up -d --build
```

- **Adresse:** Die Anwendung ist danach unter `http://<server>:8080` erreichbar. Im Echtbetrieb gehört HTTPS davor ([HTTPS](#https)); solange sie über `http://` aufgerufen wird, warnen die Einrichtungsliste und „Einstellungen → Sicherheit“.
- **Migrationen:** Beim Start spielt der Server ausstehende Schemaänderungen ein (nummerierte SQL-Dateien, Version in `public.forga_schema_migrations`). Für ein Update genügen ein neues Image und ein Neustart. Nach der Baseline (Version 1) legt `0002_import_schedule.sql` die Tabelle `core.import_schedule` an (nicht mehr benutzt), `0003_saved_import.sql` die Tabellen `core.saved_import` und `core.saved_import_entry` für die gespeicherten Kalenderimporte und übernimmt vorhandene Zeitpläne; ein älteres Image startet danach nicht mehr (siehe Rückweg).
- **Ersteinrichtung:** Beim ersten Aufruf mit leerer Datenbank fragt die Anwendung den Einrichtungsschlüssel, den Namen der Feuerwehr und das erste Administratorkonto (mit E-Mail-Adresse) ab. Der Schlüssel verhindert, dass jemand, der die frische Installation zuerst erreicht, sich zum Administrator macht. Ist `FORGA_SETUP_TOKEN` gesetzt, ist er dessen Wert; sonst erzeugt der Server beim Start einen zufälligen Schlüssel und schreibt ihn ins Protokoll (`docker compose -f docker/compose.yml logs forga`, Zeile „Setup token: …“). Nach einem Neustart gilt ein neuer Schlüssel. Sobald ein Benutzer existiert, ist die Einrichtung gesperrt.
- **Nach der Einrichtung:** Die Startseite zeigt Administratoren eine Liste, was noch fehlt: Adresse von f.orga, E-Mail-Versand, Abteilungen, Kataloge, die Einstellungen jedes aktiven Moduls und weitere Benutzer. Weitere Benutzer lädt man unter „Verwaltung → Benutzer“ aus der Personalakte ein; dafür müssen Adresse und E-Mail-Versand eingerichtet sein.
- **Image:** Nach einem grünen Lauf von `CI` auf `main` liegt das fortlaufende Image unter `ghcr.io/stixx200/f.orga:<Commit>` und `ghcr.io/stixx200/f.orga:main` (unveröffentlicht / Continuous). Versions-Tags für den Produktivbetrieb entstehen mit einem Git-Tag `vX.Y.Z` und lauten `ghcr.io/stixx200/f.orga:X.Y.Z` (Workflow `release.yml`, siehe [Entwicklung – Release](entwicklung.md#release)). Compose baut weiter lokal. Zum Ziehen statt Bauen `image: ghcr.io/stixx200/f.orga:main` bzw. ein Versions-Tag setzen und `build` weglassen. Solange das Paket privat ist, braucht der Server ein Lese-Token. Ein Update bleibt: neues Image, Neustart; Migrationen laufen beim Start.

| Variable | Bedeutung | Standard |
| --- | --- | --- |
| `POSTGRES_PASSWORD` | Passwort des Superusers `forga` der Datenbank (nur Verwaltung), Pflicht | – |
| `FORGA_DB_APP_PASSWORD` | Passwort der Datenbankrolle `forga_app`, mit der sich die Anwendung verbindet (kein Superuser, siehe [Datenbankrolle der Anwendung](#datenbankrolle-der-anwendung)), Pflicht; bei den Stufen `FORGA_DB_APP_PASSWORD_REAL`, `_TEST` | – |
| `FORGA_PORT` | Port auf dem Host | `8080` |
| `FORGA_STAGE` | Art des Systems: `production` (Echtdaten), `test` (nur Demodaten: Band „Testsystem – nur Demodaten“ auf jeder Seite, Datenübernahme aus MP-Feuer und Import von Personen gesperrt, Wiederherstellung einer Sicherung des Echtsystems nur mit Begründung und Löschen nach 7 Tagen) oder `development`. Ein anderer Wert verhindert den Start. Siehe [Datenschutz](datenschutz.md#echt--test--und-entwicklungssystem-l6). | `production` (Image, Compose), ohne Angabe `development` |
| `FORGA_HOST` | Adresse, an die der Server bindet: eine Schnittstelle (z. B. `10.0.0.5`) oder `0.0.0.0` für alle. Ohne Angabe alle Schnittstellen. Nur ohne Docker; im Container bestimmt `FORGA_PORT` (`127.0.0.1:8080`), an welche Adresse des Hosts der Port gebunden ist. | alle |
| `FORGA_SECURE_COOKIES` | Cookies auch ohne `https://`-Adresse nur über HTTPS senden. Automatisch, sobald die Adresse von f.orga mit `https://` beginnt oder die Anfrage über HTTPS kam. | `false` |
| `FORGA_MAIL_TRANSPORT` | `memory`: E-Mails nur im Speicher sammeln statt per SMTP zu senden (Tests, Vorführung) | SMTP |
| `FORGA_DIGEST_SCHEDULER` | `off`: wöchentliche Sammel-E-Mail nicht automatisch senden | an |
| `FORGA_IMPORT_SCHEDULER` | `off`: gespeicherte Kalenderimporte nach Zeitplan (Importseite, Reiter „Gespeicherte Importe“) nicht automatisch ausführen; „Jetzt ausführen“ bleibt möglich | an |
| `FORGA_RETENTION_SCHEDULER` | `off`: Aufbewahrungsplan (Audit-Log kürzen, Uploads löschen, Fristen je Datenkategorie, neue Fälle der Aussonderung) nicht automatisch anwenden, sondern nur über „Einstellungen → Aufbewahrung → Jetzt anwenden“ oder „Aussonderung → Liste aktualisieren“. Sonst laufen sie eine Minute nach dem Start und danach täglich. | an |
| `FORGA_SETUP_TOKEN` | Einrichtungsschlüssel für die Ersteinrichtung. Ohne Angabe erzeugt der Server einen und schreibt ihn ins Protokoll. Compose reicht ihn an den Container durch. | zufällig |
| `FORGA_DOMAIN`, `FORGA_TLS`, `FORGA_CERT_DIR` | Nur Compose, Dienst `caddy`: Hostname, Zertifikat (E-Mail-Adresse = Let's Encrypt, `"/certs/forga.crt /certs/forga.key"` = eigenes Zertifikat), Ordner der eigenen Zertifikate (Standard `docker/certs`). Siehe [HTTPS](#https). | – |
| `FORGA_TRUST_PROXY` | Reverse Proxy vor f.orga, dem `X-Forwarded-For` und `X-Forwarded-Proto` geglaubt werden: der Wert sagt, wie vielen Proxys geglaubt wird. Eine Zahl `n` (z. B. `1`) bedeutet: die letzten `n` Einträge von `X-Forwarded-For` stammen von den `n` Proxys davor, Client ist der Eintrag `n` von rechts (ein vom Client selbst vorangestellter Eintrag links zählt nie). Namen und Netze (`loopback`, `linklocal`, `uniquelocal`, Adressen oder Netze, durch Komma getrennt) bedeuten: die Gegenstelle muss ein solcher Proxy sein, dann gilt der erste Eintrag von rechts, der kein solcher Proxy ist; ist die Gegenstelle keiner, ist sie selbst der Client. IPv4-Adressen in IPv6-Schreibweise (`::ffff:…`) werden als IPv4 gelesen. Das Vertrauen wirkt auch auf den Adressfilter der Tokens. Nur dann gelten Anfragebegrenzung und Anmeldesperre für die Adresse des Benutzers statt für die des Proxys (sonst sperren Fehlversuche einen Benutzernamen für alle), und nur dann erkennt f.orga HTTPS (HSTS, `Secure`-Cookies, Einrichtungsliste). Nur setzen, wenn wirklich ein Proxy davor steht, sonst kann jeder seine Adresse fälschen. Compose reicht ihn an den Container durch. | aus |
| `FORGA_PUBLIC_URL` | Adresse von f.orga, falls nicht in den Einstellungen (`brigade.publicUrl`); für Links in E-Mails und die Rücksprungadresse der OIDC-Anmeldung. In den Einstellungen nur `https://…` (`http://` nur für `localhost`). Mit `https://` gehen Cookies nur verschlüsselt. Compose reicht sie an den Container durch (bei den Stufen `FORGA_PUBLIC_URL_REAL`, `_TEST`). | – |
| `FORGA_SECRET_KEY` | Server-Schlüssel (32 Byte, Base64, z. B. `openssl rand -base64 32`). Verschlüsselt die Geräteschlüssel der Infoterminals (AES-256-GCM), damit sich ihr Link wieder anzeigen lässt, die beim Import gemerkten Kalenderadressen und die Adressen der Zeitpläne für Kalenderimporte (ohne ihn wird keine Adresse gespeichert; nach einer Änderung des Schlüssels oder einer Wiederherstellung auf einem Server mit anderem Schlüssel lassen sich die Zeitpläne nicht mehr lesen, ihr Lauf endet mit `imports.schedule.addressUnreadable` und die Adresse muss neu eingegeben werden), die Passphrase der Datensicherung und die Geheimnisse des zweiten Faktors (TOTP). Er ist außerdem der Schlüssel des HMAC der Führerschein-Aufkleber (Transponder-Kennungen werden nur als HMAC gespeichert): Nach einer Änderung müssen die Aufkleber neu registriert werden. **Pflicht für den zweiten Faktor, das Modul Infoterminal und geplante Sicherungen:** Ohne ihn lässt sich kein zweiter Faktor einrichten (`auth.mfaNoSecretKey`), Bereiche mit Step-up (Verwaltung, sensible Daten) bleiben gesperrt; wird er geändert, müssen alle Benutzer ihren Faktor nach Zurücksetzen neu einrichten. Ohne ihn lässt sich kein Terminal anlegen (`info-terminal.noSecretKey`) und keine Passphrase speichern (`backup.noSecretKey`, dann nur „Jetzt sichern“ mit Eingabe der Passphrase). Wird er geändert, lassen sich vorhandene Links nicht mehr anzeigen (die Geräte arbeiten weiter, bis ein neuer Link erzeugt wird) und die Passphrase muss neu eingegeben werden. Er steht in keiner Sicherung: getrennt im Passwortsafe aufbewahren. Je System ein eigener Wert. | – |
| `FORGA_BACKUP_ROOT` | Wurzel der Zielordner der Datensicherung; im Container `/backups` (Compose). Ohne Angabe ist das Modul nur lesbar („nicht eingerichtet“). | `/backups` (Compose) |
| `FORGA_BACKUP_DIR` | Nur Compose: Ordner auf dem Host, der als `/backups` eingebunden wird (z. B. ein auf dem Host eingebundenes NAS), Eigentümer UID 1000 (`forga`). Leer: Docker-Volume `forga-backups`. | Volume |
| `FORGA_INSTANCE` | Name der Installation in Dateinamen und Sicherungen (`forga-<name>-JJJJ-MM-TT_HHMM.forgabackup`); bei den Stufen `real` und `test` | `forga` |
| `FORGA_BACKUP_SCHEDULER` | `off`: keine geplanten Sicherungen (Tests; beim Testsystem der Stufen Standard, `FORGA_BACKUP_SCHEDULER_TEST=on` schaltet sie ein) | an |
| `FORGA_PG_BIN` | Ordner mit `pg_dump`, `pg_restore` und `psql`, falls sie nicht im `PATH` liegen (Entwicklung: `tools/pg-docker`, siehe [Entwicklung](entwicklung.md)) | `PATH` |
| `FORGA_MAINTENANCE_FILE` | Merker des Wartungsmodus während einer Wiederherstellung; muss den Neustart des Prozesses überstehen | `/tmp/forga-maintenance` |
| `FORGA_RESTORE_EXIT` | `off`: der Prozess beendet sich nach einer Wiederherstellung nicht selbst (Tests) | an |
| `FORGA_IMPORT_URL_ALLOW_PRIVATE` | `true`: Kalender beim Import auch von lokalen und privaten Adressen laden (Loopback, `10.…`, `172.16–31.…`, `192.168.…`, `fd…`, Link-Local), z. B. von einem Kalenderserver im eigenen Netz. Sonst lehnt der Server solche Adressen ab (`imports.urlForbidden`), damit niemand über den Import Dienste im internen Netz abfragt. | `false` |
| `FORGA_IMAGE_SEARCH` | `false`: keine Bildersuche im Internet und keine Automatik für Fotos (Geräte, Fahrzeuge, Kleidungsartikel); Hochladen und Hinzufügen per Adresse bleiben. Sonst fragt der Server auf Wunsch eines Benutzers Openverse und Wikimedia Commons ab (ausgehendes HTTPS, siehe „Datenschutz im Betrieb“). | `true` |

### HTTPS

Passwörter, Sitzungen und Gesundheitsdaten gehören nur verschlüsselt ins Netz (Art. 32 DSGVO). Der optionale Dienst Caddy übernimmt TLS:

```bash
# docker/.env: FORGA_DOMAIN=forga.feuerwehr-musterstadt.de, FORGA_PUBLIC_URL=https://forga.feuerwehr-musterstadt.de,
# FORGA_TRUST_PROXY=uniquelocal, FORGA_PORT=127.0.0.1:8080
FORGA_TLS=admin@feuerwehr-musterstadt.de docker compose -f docker/compose.yml --profile https up -d # Let's Encrypt
FORGA_TLS="/certs/forga.crt /certs/forga.key" docker compose -f docker/compose.yml --profile https up -d # Zertifikat der Gemeinde in docker/certs
docker compose -f docker/compose.yml --profile https-internal up -d # interne Zertifizierungsstelle
```

- **Let's Encrypt** braucht einen öffentlichen Namen und die Ports 80 und 443 aus dem Internet; Caddy erneuert das Zertifikat selbst.
- **Eigenes Zertifikat** (z. B. vom IT-Dienstleister der Gemeinde): Zertifikat mit Zwischenzertifikaten und Schlüssel in `docker/certs` (oder `FORGA_CERT_DIR`); die Erneuerung bleibt beim IT-Dienstleister.
- **Intern** (Profil `https-internal`): Caddy stellt das Zertifikat selbst aus. Das Stammzertifikat liegt im Volume `caddy-data` unter `caddy/pki/authorities/local/root.crt` (Container-Pfad `/data/caddy/pki/authorities/local/root.crt`, z. B. mit `docker compose … cp` holen) und wird auf allen Geräten installiert, sonst warnt der Browser.
- `FORGA_TRUST_PROXY=uniquelocal` lässt f.orga der Adresse und dem Protokoll glauben, die Caddy aus dem Docker-Netz weitergibt; ohne ihn sperren fünf falsche Passwörter einen Benutzernamen für alle und f.orga hält jede Anfrage für HTTP. `FORGA_PORT=127.0.0.1:8080` bindet den direkten Port nur an den Host, damit niemand an Caddy vorbei kommt.
- Mit `https://` in `FORGA_PUBLIC_URL` (oder „Adresse von f.orga“) gehen Cookies nur verschlüsselt; über HTTPS sendet f.orga HSTS (zwei Jahre). Danach ist f.orga nicht mehr über `http://` zu bedienen.
- Caddy schreibt kein Zugriffsprotokoll. Wer eines einschaltet (`log` im `docker/Caddyfile`), speichert IP-Adressen und legt eine Löschfrist fest.
- Ein anderer Reverse Proxy (z. B. nginx der Gemeinde) geht genauso: TLS dort, `X-Forwarded-For` und `X-Forwarded-Proto` setzen, `FORGA_TRUST_PROXY` auf seine Adresse.

### Echt- und Testsystem

**Echt- und Testsystem nebeneinander** (`docker/compose.stages.yml`): zwei getrennte Instanzen aus demselben Image, jede mit eigener Datenbank und eigenen Volumes. Das Echtsystem (`FORGA_STAGE=production`) ist für echte Daten (z. B. die MP-Feuer-Datenübernahme), das Testsystem (`FORGA_STAGE=test`) nur für Demodaten: Es zeigt auf jeder Seite das Band „Testsystem – nur Demodaten“, sperrt die Datenübernahme aus MP-Feuer und den Import von Personen und nimmt eine Sicherung des Echtsystems nur mit Begründung an; deren Daten löscht es nach 7 Tagen vollständig (danach neue Einrichtung). Gewechselt wird über die Adresse; Sitzungen und Daten bleiben getrennt.

```bash
cp docker/.env.example docker/.env # Passwörter und Einrichtungsschlüssel setzen
docker compose -f docker/compose.stages.yml up -d --build
FORGA_URL=http://localhost:8081 FORGA_SETUP_TOKEN=<FORGA_SETUP_TOKEN_TEST> pnpm run seed # Demodaten ins Testsystem
```

`pnpm run seed` lehnt ein Echtsystem (`FORGA_STAGE=production`) ab. Seine Personen kommen ins Testsystem nur, weil der Import als Demodaten gekennzeichnet ist.

| System | Adresse | Variablen |
| --- | --- | --- |
| Echtsystem | `http://<server>:8080` | `POSTGRES_PASSWORD_REAL`, `FORGA_DB_APP_PASSWORD_REAL`, `FORGA_SETUP_TOKEN_REAL`, `FORGA_SECRET_KEY_REAL`, `FORGA_PUBLIC_URL_REAL`, `FORGA_BACKUP_DIR_REAL`, `FORGA_REAL_PORT`, gemeinsam `FORGA_TRUST_PROXY`; fest `FORGA_STAGE=production` |
| Testsystem | `http://<server>:8081` | `POSTGRES_PASSWORD_TEST`, `FORGA_DB_APP_PASSWORD_TEST`, `FORGA_SETUP_TOKEN_TEST`, `FORGA_SECRET_KEY_TEST`, `FORGA_PUBLIC_URL_TEST`, `FORGA_BACKUP_DIR_TEST`, `FORGA_BACKUP_SCHEDULER_TEST`, `FORGA_TEST_PORT`, gemeinsam `FORGA_TRUST_PROXY`; fest `FORGA_STAGE=test` |

Jedes System sichert sich selbst in einen eigenen Ordner (`FORGA_BACKUP_DIR_REAL` bzw. `_TEST`, sonst die Volumes `forga_real_backups` und `forga_test_backups`), mit eigener Passphrase und eigenem `FORGA_SECRET_KEY`. Das Testsystem kann eine Sicherung des Echtsystems wiederherstellen (Wiederherstellungsprobe): Datei unter „Sicherungen“ hochladen, mit der Passphrase des Echtsystems und einer Begründung (Audit-Log). Nach 7 Tagen löscht das Testsystem alle Daten und die hochgeladene Datei und verlangt danach die Einrichtung neu; bis dahin nennt die Übersicht der Datensicherung den Tag.

Die Datei hat den eigenen Projektnamen `forga-stages` und feste Volumenamen (`forga_real_db`, `forga_test_db` …), damit sie nicht mit `docker/compose.dev.yml` im selben Verzeichnis kollidiert. Das Testsystem lässt sich jederzeit neu aufsetzen, ohne das Echtsystem zu berühren: `docker compose -f docker/compose.stages.yml rm -sf forga-test db-test && docker volume rm forga_test_db`, danach `up -d` und erneut `pnpm run seed`.

### E-Mail, Anmeldung

**E-Mail:** Für die wöchentliche Sammel-E-Mail mit den Fristen, Einladungen und „Passwort vergessen“ braucht es in den Einstellungen (Abschnitt `smtp`) Server und Absender. Wochentag und Uhrzeit stehen im Abschnitt `reminders`. Benutzer bekommen die E-Mail nur mit hinterlegter E-Mail-Adresse. Scheitert der Versand, nennt die Meldung die Ursache (`mail.authFailed`: Benutzer/Passwort, `mail.connectionFailed`: Server/Port, `mail.tlsFailed`: Port/STARTTLS, `mail.rejected`: Absender/Empfänger); Einzelheiten stehen im Protokoll des Containers. Der Knopf „Test-E-Mail an mich senden“ prüft die gespeicherten Einstellungen.

**Anmeldung mit dem Konto der Gemeinde (OIDC):** Der Anmeldeknopf erscheint nur mit eingetragener Adresse von f.orga. „Verbindung testen“ in den Einstellungen lädt die Konfiguration des Anbieters; ist er nicht erreichbar oder der Aussteller falsch, lautet der Fehler `auth.oidcDiscoveryFailed`. Die erste Anmeldung verknüpft nur über eine vom Anbieter bestätigte E-Mail-Adresse (`email_verified`). Mit „Verknüpfen über Benutzername“ wird nie automatisch verknüpft, weil der Benutzername beim Anbieter weder eindeutig noch bestätigt ist; dann verknüpft jeder Benutzer sein Konto selbst im Profil. Ebenso Administrator-Konten: Konten mit einem Verwaltungsrecht aus den Gruppen Verwaltung (`core.*`), Datenschutz (`privacy.*`) oder Datensicherung (`backup.*`) (dazu gehört `*`); ausgenommen sind `core.audit.read`, `core.tokens.personal`, `privacy.consents` und `backup.notify`. Konten mit feuerwehrweitem `….manage` eines Moduls werden dagegen automatisch verknüpft; das gilt auch für die Verzeichnisprüfung (siehe unten) – dieselbe Regel (`oidc::is_administrator_account`).

**Aufbewahrung:** Daten werden erst anonymisiert oder gelöscht, wenn ein Administrator unter „Verwaltung → Einstellungen → Aufbewahrung“ Fristen und Aktionen wählt (Standard: nichts, nur das Audit-Log nach 2 Jahren). Die Seite zeigt je Zeile, wie viele Datensätze jetzt betroffen wären. Gerade nach einer Datenübernahme mit alten Austritten und Einsätzen sollten die Fristen bewusst gewählt werden; Anonymisieren und Löschen lassen sich nicht rückgängig machen. Gelöschte Daten bleiben in älteren Sicherungen bis zu deren Ablauf. Einzelheiten: [Aufbewahrungsplan](aufbewahrung.md).

**Passwort vergessen:** Die Antwort ist immer gleich, ob es das Konto gibt oder nicht; Suche und Versand laufen nach der Antwort. Je Absenderadresse sind 20 Anfragen in 15 Minuten erlaubt, je Konto werden höchstens drei Links in 15 Minuten verschickt (Zähler in der Datenbank, siehe [Datenschutz](datenschutz.md#passwörter-und-anfragebegrenzung-l24)). Hinter einem Reverse Proxy zählt die Adresse des Benutzers nur mit `FORGA_TRUST_PROXY`, sonst teilen sich alle die Adresse des Proxys. Eine E-Mail-Adresse gehört zu höchstens einem aktiven Benutzer; haben ältere Daten eine Adresse doppelt, setzt sie keines der Konten zurück, dann hilft der Benutzername.

**Anmeldesperre:** Nach fünf falschen Passwörtern ist der Benutzername eine Minute gesperrt, aber nur für die Adresse, von der die Versuche kamen; der Inhaber meldet sich von seinem Gerät weiter an. Die Zähler liegen in der Datenbank (nur als Hash) und überstehen einen Neustart. Hinter einem Reverse Proxy braucht das `FORGA_TRUST_PROXY`, sonst sperren Fehlversuche den Benutzernamen für alle.

**Sitzungen:** Ohne Bedienung endet eine Sitzung nach 60 Minuten (Konten mit Verwaltungsrechten) bzw. 8 Stunden; „Angemeldet bleiben“ (14 Tage) gibt es nur für Konten ohne Verwaltungsrechte. Einstellbar unter „Verwaltung → Einstellungen → Sicherheit“ ([Datenschutz](datenschutz.md#sitzungen-l16)). Auf geteilten Rechnern der Wache trotzdem ein eigenes Benutzerkonto des Betriebssystems mit Bildschirmsperre verwenden.

### Datenbankrolle der Anwendung

Die Anwendung verbindet sich nicht als Superuser: `DATABASE_URL` in `docker/compose.yml` und `docker/compose.stages.yml` nennt die Rolle `forga_app` mit `FORGA_DB_APP_PASSWORD` (bei den Stufen `FORGA_DB_APP_PASSWORD_REAL`, `_TEST`). Sie besitzt die Datenbank `forga` mit allen Schemas und Tabellen und darf Datenbanken anlegen (Wiederherstellung in eine neue Datenbank mit Tausch), ist aber kein Superuser: Sie kann keine Dateien des Servers lesen, keine Programme starten (`COPY … PROGRAM`), keine Erweiterungen oder Funktionen in C anlegen und keine anderen Rollen ändern. Der Superuser `forga` (`POSTGRES_PASSWORD`) bleibt für die Verwaltung (`docker/backup.sh`, Rücktausch von Hand).

- **Neue Installation:** `docker/db/10-app-role.sh` liegt unter `/docker-entrypoint-initdb.d` des Dienstes `db` und legt die Rolle beim ersten Start mit leerem Volume an.
- **Bestehende Installation** (vor dem Update angelegt): `FORGA_DB_APP_PASSWORD` in `docker/.env` setzen, dann einmal

 ```bash
 F=docker/compose.yml # bzw. compose.stages.yml mit db-real und db-test
 docker compose -f $F up -d db
 docker compose -f $F exec db sh /docker-entrypoint-initdb.d/10-app-role.sh
 docker compose -f $F up -d
 ```

 Das Skript ist wiederholbar: Es legt die Rolle an bzw. setzt ihr Passwort und übergibt Datenbank, Schemas, Tabellen und Sequenzen an `forga_app`.
- Die Entwicklung (`docker/compose.dev.yml`, `pnpm run dev`) bleibt beim Benutzer `forga`.

### Datenschutz im Betrieb

f.orga verarbeitet personenbezogene Daten und Gesundheitsdaten der Mitglieder. Die Verwaltung des Datenschutzes (Anfragen, Verzeichnis, Datenpannen, Einwilligungen, Leseprotokoll) ist das Modul Datenschutz (`privacy`, standardmäßig aktiv, unter „Verwaltung → Module“ abschaltbar); die Sicherheit (zweiter Faktor, Sitzungen, HTTPS, Aufbewahrungsplan) liegt im Core ([Datenschutz](datenschutz.md#aufteilung-modul-datenschutz-und-sicherheit-des-core)). Was der Betrieb dazu beiträgt (Art. 28 und 32 DSGVO; das [Verzeichnis](datenschutz.md#auftragsverarbeiter-und-betrieb-l25) nennt die technischen Empfänger aus der Konfiguration):

- **Auftragsverarbeiter (Art. 28):** Wer den Server betreibt oder auf ihn zugreifen kann, verarbeitet die Daten im Auftrag der Gemeinde. Mit jedem braucht die Gemeinde einen Vertrag zur Auftragsverarbeitung: Hoster bzw. Rechenzentrum, IT-Dienstleister (Betrieb, Updates, Sicherung), E-Mail-Anbieter (SMTP), Anmeldedienst (OIDC, z. B. Microsoft 365), Betreiber des Sicherungsziels (NAS, Cloud-Speicher) und der Entwickler bzw. Dienstleister, falls er zur Fernwartung zugreift. Das Verzeichnis listet Server, E-Mail-Server, Anmeldedienst und Sicherungsziel automatisch unter „Technische Empfänger und Auftragsverarbeiter“.
- **Hosting:** Server in der EU, Datenträger verschlüsselt (Festplattenverschlüsselung des Hosts, z. B. LUKS; f.orga verschlüsselt die Datenbank nicht selbst, Entscheidung 5), Zutritt zum Serverraum geregelt, Betriebssystem und Docker aktuell. `docker/.env` (Passwörter, `FORGA_SECRET_KEY`) nur für Administratoren lesbar.
- **Fernwartung:** nur über einen gesicherten Zugang (VPN oder SSH mit Schlüssel), nur anlassbezogen und dokumentiert (wer, wann, warum); Zugriff auf die Anwendung über eigene Benutzerkonten, nicht über geteilte. „Anmelden als“ ist in f.orga protokolliert und wird dem Benutzer angezeigt.
- **Protokolle mit IP-Adressen:** f.orga selbst speichert Adressen nur gekürzt (Sitzungen, „Angemeldete Geräte“) bzw. als Hash (Anfragebegrenzung, einen Tag); das Audit-Log enthält bei fehlgeschlagenen Schlüsseln der Infoterminals die Adresse und folgt seiner Frist. Caddy schreibt kein Zugriffsprotokoll. Wer am Reverse Proxy (Caddy, nginx der Gemeinde) oder in der Firewall ein Zugriffsprotokoll einschaltet, legt eine kurze Löschfrist fest (z. B. 7 Tage, `log { output file … { roll_keep_for 168h } }` in Caddy) und nimmt es ins Verzeichnis auf. Die Protokolle der Container (`docker compose logs`) enthalten keine Personendaten außer Fehlermeldungen; ihre Größe lässt sich mit den Logging-Optionen von Docker begrenzen (`max-size`, `max-file`).
- **Sicherungen:** verschlüsselt (Modul Datensicherung standardmäßig, `docker/backup.sh --encrypt`), eine Kopie außer Haus, Passphrase und `FORGA_SECRET_KEY` getrennt im Passwortsafe; gelöschte Daten bleiben in älteren Sicherungen bis zu deren Ablauf.
- **Bildersuche und Bilder per Adresse:** Der Server baut auf Wunsch eines Benutzers ausgehende HTTPS-Verbindungen auf: zu `api.openverse.org` und `commons.wikimedia.org` (Suche, Vorschaubilder) und zu den Servern, die die gewählten Bilder liefern (Bilder von Openverse stammen von beliebigen Fotoseiten; bei „Per Adresse“ ist es die eingegebene Adresse). Gesendet werden nur die Suchbegriffe (Bezeichnung, Hersteller, Fahrzeugtyp, nie Personendaten) und die Adresse des Servers als Absender, ohne Cookies und ohne Benutzerkennung; der User-Agent nennt f.orga und das GitHub-Projekt. Der Browser verbindet sich nie mit diesen Anbietern: Vorschauen und Bilder liefert der Server von der eigenen Adresse (`img-src 'self' data: blob:` bleibt). Ohne ausgehenden Zugang antwortet die Suche mit `imageSearch.unavailable`; Hochladen geht weiter. Wer die Suche nicht will, setzt `FORGA_IMAGE_SEARCH=false`. Openverse und Commons begrenzen anonyme Anfragen; bei einer Sperre meldet f.orga „nicht erreichbar“ und der Benutzer versucht es später oder lädt ein Bild hoch. Übernommene Bilder tragen Urheber, Lizenz und Quelle (CC BY und CC BY-SA verlangen die Namensnennung); wer ein Bild per Adresse einträgt, prüft selbst, ob er es nutzen darf. Private Adressen sind gesperrt (SSRF, siehe Architektur).
- **Infoterminals:** nicht in öffentlich zugänglichen Räumen aufstellen, Bildschirm nicht von außen einsehbar; bei Verlust des Geräts den Link neu erzeugen oder das Terminal widerrufen.
- **Folgenabschätzung (Art. 35):** Ob für die Tätigkeiten mit Gesundheitsdaten eine Folgenabschätzung nötig ist, entscheidet der Verantwortliche mit dem DSB; das Verzeichnis exportiert die Angaben dafür („Angaben für die Folgenabschätzung“).

### Schemamigration beim Start und Rückweg

Der Server `forga-server` ist der einzige Server. Er migriert das Schema beim Start selbst: Eine leere Datenbank bekommt die Baseline (`0001_baseline.sql`), eine Datenbank, die bereits genau diesen Stand hat (die 18 Migrationen des früheren Nest-Servers), wird ohne Änderung übernommen und nur die Version eingetragen. Zwei gleichzeitig startende Prozesse migrieren nicht doppelt. Wer ein Update vorab prüfen will, führt die Migration allein aus, ohne dass Anfragen bedient werden:

```bash
docker compose -f docker/compose.yml run --rm --no-deps forga forga-server migrate
```

- **Vorher sichern** (`docker/backup.sh`).
- **Update:** `docker compose -f docker/compose.yml up -d --build forga` (bzw. neues Image ziehen); der Container wird neu erstellt, die Datenbank bleibt. Nicht während einer Wiederherstellung ausführen: Wartungsdatei und `FORGA_RESTORE_EXIT` überstehen kein Neuanlegen des Containers.
- **Hintergrundjobs** (Aufbewahrungsfristen, Wochenübersicht, Atemschutz-Ampel, Datenschutz-Bereinigung, Datensicherung) laufen im einen Server mit den Schaltern `FORGA_RETENTION_SCHEDULER`, `FORGA_DIGEST_SCHEDULER`, `FORGA_STATUS_SCHEDULER`, `FORGA_PRIVACY_SCHEDULER` und `FORGA_BACKUP_SCHEDULER` (`off` schaltet einen Job aus).
- **Rückweg auf ein älteres Image:** Solange noch keine Schemaänderung nach der Baseline eingespielt ist, startet auch ein älteres Image desselben Schemas wieder (`docker compose up -d --no-deps forga` mit dem früheren Image oder Stand des Repositories). Sobald eine Datei nach `0001` angewendet ist, ist die Datenbank neuer als ältere Images: diese brechen den Start ab, und ein früherer Nest-Server kennt die Änderung nicht. Dann hilft nur das Wiederherstellen einer Sicherung aus der Zeit davor.
- **Protokoll:** `RUST_LOG` (Standard `info`) steuert die Ausführlichkeit des Protokolls (`docker compose -f docker/compose.yml logs forga`).

### Anmeldung mit Active Directory

Der Server kann Benutzername und Passwort gegen einen Windows-Domänencontroller prüfen (klassisches Active Directory, LDAP-Bind). Es gibt keine Anmeldung per Kerberos oder NTLM (kein Single Sign-on).

**Einrichtung:** Verwaltung → Einstellungen → Anmeldung (Berechtigung „Einstellungen verwalten“). Dort stehen die Wege zur Anmeldung auf einer Seite: Benutzername und Passwort, Konto der Gemeinde (OIDC) und Active Directory, jeweils mit Zustand (Aktiv, Aus, Nicht verfügbar) und eigenem Abschnitt; die früheren Adressen `?tab=oidc` und `?tab=directory` öffnen diese Seite am jeweiligen Abschnitt. Der Abschnitt heißt `directory` in `core.setting`, eine Schemaänderung ist nicht nötig. Das Passwort des Dienstkontos liegt wie die E-Mail- und OIDC-Geheimnisse verschlüsselt (`FORGA_SECRET_KEY`) und wird nie ausgeliefert. „Verbindung testen“ prüft die gespeicherten Einstellungen: Verbindung, Dienstkonto, Suche.

Beispiel für die Domäne `example.local` (NetBIOS `EXAMPLE`):

| Feld | Wert |
|---|---|
| Domänencontroller | `ldaps://dc1.example.local:636` (je Zeile einer, weitere sind Ersatz) |
| Domäne / UPN-Suffix | `EXAMPLE` / `example.local` |
| Suchbasis | `DC=example,DC=local` |
| Dienstkonto | `CN=svc-forga,OU=Dienstkonten,DC=example,DC=local` mit Leserecht |
| Suchfilter | `(&(objectClass=user)(sAMAccountName={username}))` (Vorgabe) |
| Gruppe (optional) | `CN=f.orga,OU=Gruppen,DC=example,DC=local`, mit Dienstkonto; „verschachtelte Gruppen“ nutzt die Regel 1.2.840.113556.1.4.1941 |

**Benutzer aus dem Active Directory:** Ist das Active Directory eingerichtet, bietet „Benutzer anlegen“ den Schalter „Konto kommt aus dem Active Directory“. Dann entfällt das Passwort; „Konto abrufen“ (`POST /api/core/settings/directory/lookup`, genauer Anmeldename, keine Suche) füllt Anzeigename und E-Mail-Adresse aus dem Verzeichnis, ein unbekannter Name wird gemeldet und das Konto kann trotzdem angelegt werden. Ist das Konto im Verzeichnis gesperrt oder nicht in der Gruppe, warnt die Oberfläche und fragt vor dem Anlegen nach. „Verbindung testen“ steht im Anmeldeabschnitt, prüft die gespeicherten Einstellungen (bei ungespeicherten Änderungen ist der Knopf gesperrt) und zeigt das letzte Ergebnis mit Uhrzeit neben dem Knopf. Eingeschaltet verlangt das Speichern mindestens einen Domänencontroller, mit Dienstkonto die Suchbasis, ohne Dienstkonto Domäne oder UPN-Suffix; die Seite markiert die Felder. Der Modus „Alle Konten außer Administrator-Konten“ fragt beim Speichern nach, weil sich sonst nicht erreichbare Konten aussperren könnten. Mit `directory: true` verschwindet ein vorhandenes lokales Passwort (es gilt auch nach einem Zurückstellen nicht wieder) und offene Links zum Setzen eines Passworts werden ungültig. Zurück auf ein lokales Konto (`directory: false`) geht nur mit neuem Passwort im selben Aufruf, sonst `users.passwordRequired`. Ein Konto auf der Liste bekommt keine Administrator-Rechte (`users.directoryNotForAdministrators`); das Zurücksetzen des Passworts per E-Mail ist für Konten mit Verzeichnisprüfung gesperrt (Audit `auth.password-reset-directory`). Beim Anlegen (`directory: true` in `POST /api/core/users`) kommt das Konto im Modus „ausgewählte Konten“ in die Liste `users` des Abschnitts `directory`; beim Bearbeiten wechselt derselbe Schalter zwischen Verzeichnis und lokalem Passwort. Administrator-Konten bleiben lokal (Fehlercode `users.directoryNotForAdministrators`), ohne nutzbares Verzeichnis `users.directoryUnavailable`. `GET /api/core/settings/directory/status` meldet der Oberfläche, ob die Funktion verfügbar ist.

**Wer über das Active Directory geprüft wird:** entweder nur die ausgewählten Konten oder alle Konten außer Administrator-Konten. Administrator-Konten bleiben immer lokal, damit f.orga ohne Domänencontroller erreichbar bleibt. Ein Administrator-Konto hält mindestens ein Verwaltungsrecht aus den Gruppen „Verwaltung“ (`core.*`), „Datenschutz“ (`privacy.*`) oder „Datensicherung“ (`backup.*`) (die Rolle Administrator mit `*` gehört dazu), unabhängig vom zweiten Faktor. Das Lesen des Audit-Logs (`core.audit.read`), die Selbstbedienungsrechte (`core.tokens.personal`, `privacy.consents`, `backup.notify`) und alle Rechte anderer Module machen kein Administrator-Konto: Kommandanten, Mitglieder, Atemschutzbeauftragte, Abteilungskommandanten, Modulverwalter und andere Rollen dürfen sich per Active Directory anmelden. Wer einem Konto ein solches Recht gibt, das bereits aus dem Verzeichnis kommt, schließt es damit von der Verzeichnisprüfung aus (Anmeldung dann nur lokal mit Passwort); das Anlegen oder Ändern mit solchen Rollen und `directory: true` lehnt der Server ab. Die Benutzer werden wie bisher in f.orga angelegt und bekommen dort ihre Rechte; der Benutzername entspricht dem Anmeldenamen (`sAMAccountName`). Angemeldet wird mit `name`, `DOMÄNE\name` oder `name@suffix`. Nach der Prüfung muss der Eintrag im Verzeichnis zum f.orga-Konto passen: sein `sAMAccountName` oder UPN ist der Benutzername des Kontos oder seine `mail` die E-Mail-Adresse des Kontos. Ein getipptes `name@suffix` findet das Konto zwar auch über dessen E-Mail-Adresse, meldet aber nur an, wenn der geprüfte Eintrag zu diesem Konto gehört; sonst gilt die Anmeldung als falsch (Grund `identityMismatch` im Audit-Log). Für ein so geprüftes Konto zählt das lokale Passwort nicht mehr. Das Passwort ändert der Benutzer im Active Directory (Passwortänderung in f.orga: `auth.directoryManagedPassword`); der zweite Faktor und die Änderung der E-Mail-Adresse fragen das Active-Directory-Passwort.

**Zeitgrenzen:** Verbinden, Suchen und Anmelden zusammen sind auf das Zeitlimit der Einstellungen mal Zahl der Schritte begrenzt (ein Domänencontroller, der nicht mehr antwortet, hält die Anfrage nicht fest); Suchen lesen höchstens 5 Einträge. Fehler der Verbindung („Verbindung testen“) nennt die Oberfläche nur als Code (`directory.unreachable`), die Einzelheiten stehen im Serverlog.

**Sicherheit:**
- Ein leeres Passwort erreicht den Server nie (ein einfacher Bind mit leerem Passwort wäre ein anonymer Bind).
- Anmeldename und DN-Werte werden nach RFC 4515 / 4514 maskiert; Zeichen, die in Anmeldenamen nicht vorkommen dürfen, sind abgelehnt.
- Das Zertifikat des Servers wird immer geprüft (Namen und Zertifizierungsstelle, eigene CA als PEM möglich). `ldap://` geht nur mit StartTLS oder dem ausdrücklichen Schalter „Unverschlüsselte Verbindung erlauben“.
- Gesperrte oder deaktivierte Konten (`userAccountControl`) und Nicht-Mitglieder der Gruppe werden abgewiesen. Der Benutzer sieht immer „Benutzername oder Passwort ist falsch“ (auch wenn der Domänencontroller nicht antwortet); Grund und Anlass stehen im Audit-Log (`auth.login-failed` mit `via: directory` und `reason`, erfolgreich `auth.login` mit `via: directory`) und im Serverlog.
- Fehlversuche zählen je Anmeldename und Adresse, gleich in welcher Schreibweise (`name`, `DOMÄNE\name`, `name@suffix`).

**Geprüft:** Gegen einen kleinen LDAP-Server mit Active-Directory-Attributen (Beispiel `fake_directory` im Crate `forga-core`), mit TLS und eigener CA, in `cargo test` und in `apps/server/src/directory.integration.ts` (läuft mit `FORGA_FAKE_DIRECTORY_BIN`). Nicht geprüft ist ein echter Domänencontroller. Offen bleiben dort: Kanalbindung (LDAP channel binding) und Signierung, die manche Domänen verlangen, Referrals (werden nicht verfolgt), Domänenwälder mit mehreren Domänen (Anmeldung über den globalen Katalog, Port 3269) und StartTLS gegen einen echten Server.

## Datensicherung

**Was gesichert werden muss:** Alle Daten liegen in der PostgreSQL-Datenbank, auch Binärdaten: Anhänge (Fotos, Alarmfax, Unterlagen; `core.attachment`), Wappen und Briefkopf, die erlassenen PDF-Kostenbescheide und hochgeladene Importdateien. Eine Sicherung besteht deshalb aus einem Abzug je Datenbank. Die Umgebungsdatei `docker/.env` (Passwörter, `FORGA_SECRET_KEY`) gehört getrennt und geschützt aufbewahrt; ohne den alten `FORGA_SECRET_KEY` lassen sich die Links der Infoterminals nach einer Wiederherstellung nicht mehr anzeigen (neuer Link nötig).

### In der Anwendung (Modul Datensicherung)

Optional: Unter „Verwaltung → Datensicherung“ richtet ein Administrator mit `backup.manage` eine regelmäßige, verschlüsselte Sicherung der eigenen Instanz ein, prüft Sicherungen und stellt eine Sicherung ohne Konsole wieder her (Einzelheiten in der [Architektur](architektur.md#modul-datensicherung-backup)). Voraussetzungen:

- `FORGA_BACKUP_ROOT` (Compose: `/backups`) mit einem Ordner auf dem Host (`FORGA_BACKUP_DIR`, Eigentümer UID 1000) oder, ohne Angabe, dem Volume `forga-backups`; Compose startet also auch ohne `FORGA_BACKUP_DIR`. Solange die Einstellungen nicht gespeichert sind, sichert das Modul nichts und meldet nichts (keine Warnungen, Aufgaben oder E-Mails). Ein NAS wird auf dem Host eingebunden (NFS/SMB), nicht im Container. Der Zielordner in den Einstellungen liegt darunter (Standard `forga`).
- `FORGA_SECRET_KEY` für die gespeicherte Passphrase (geplante Sicherungen).
- Die Datenbankrolle der Anwendung (`forga_app`, siehe [Datenbankrolle der Anwendung](#datenbankrolle-der-anwendung)) legt für die Wiederherstellung eine neue Datenbank an und benennt Datenbanken um; dafür hat sie `CREATEDB` und besitzt die Datenbank. Ohne `CREATEDB` stellt das Modul in die laufende Datenbank in einer Transaktion wieder her.
- Vor jeder Wiederherstellung (auch der Probe beim Prüfen) liest das Modul das Inhaltsverzeichnis des Abzugs (`pg_restore --list`) und stellt nur wieder her, wenn es ausschließlich Schemas, Tabellen mit Daten, Sequenzen, Vorgabewerte, Constraints und Indizes in Schemas von f.orga enthält; Funktionen, Trigger, Erweiterungen, Rollen, Rechte oder Systemschemas ergeben `backup.dumpForbidden`. Wiederhergestellt wird mit `--no-owner --no-privileges`.

Eine Sicherung ist eine Datei `forga-<instanz>-JJJJ-MM-TT_HHMM.forgabackup` mit Datenbank (`pg_dump`, alle Schemas) und einer lesbaren Kopie der Einstellungen ohne Geheimnisse, verschlüsselt mit der Passphrase. Ohne laufendes f.orga liest das Binär des Servers die Datei, z. B. auf einem anderen Rechner (`cargo build --release -p forga-server` im Ordner `rust`) oder im Container (`docker compose run --rm --no-deps -v "$PWD":/work -w /work forga forga-server backup …`). Es braucht weder Datenbank noch Server-Schlüssel; die Passphrase kommt aus `FORGA_BACKUP_PASSPHRASE` oder wird abgefragt, alle Prüfsummen werden geprüft:

```bash
forga-server backup info forga-real-2026-10-28_0230.forgabackup
FORGA_BACKUP_PASSPHRASE=… forga-server backup decrypt forga-real-2026-10-28_0230.forgabackup./entpackt
createdb forga && pg_restore --no-owner --dbname forga./entpackt/database.dump
```

**Wiederherstellung und Neustart:** Am Ende einer Wiederherstellung beendet sich der Prozess mit Exit-Code 0; Docker startet den Container wegen `restart: unless-stopped` neu, beim Start läuft der Migrator und die Wiederherstellung wird abgeschlossen. Ohne Neustart-Regel (oder in der Entwicklung mit `pnpm run dev`) bleibt der Server beendet; die Seite zeigt nach zwei Minuten „Bitte den Container neu starten: `docker compose restart forga`“. Der Wartungsmodus steht in `/tmp/forga-maintenance` im Container und übersteht den Neustart, nicht aber ein Neuanlegen des Containers (`docker compose up` mit geändertem Image); während einer Wiederherstellung den Container also nicht neu anlegen.

**Rücktausch von Hand,** falls der Server nach einer Wiederherstellung nicht startet (z. B. weil eine Migration scheitert): Die vorige Datenbank heißt `forga_before_<JJJJMMTT_HHMMSS>` (UTC) und bleibt 7 Tage liegen.

```bash
F=docker/compose.yml
docker compose -f $F stop forga
docker compose -f $F exec -T db psql -U forga -d postgres -c 'alter database forga rename to forga_failed' -c 'alter database forga_before_20261028_134100 rename to forga'
docker compose -f $F start forga
```

Bleibt der Wartungsmodus nach einem gescheiterten Tausch an, nennt die Seite der Wiederherstellung die Befehle; danach den Merker entfernen: `docker compose -f $F exec forga rm -f /tmp/forga-maintenance` und den Container neu starten.

### Komplette Sicherung mit `docker/backup.sh`

Das Skript bleibt für Betreiber des Servers: Es sichert alle Instanzen einer Compose-Datei (Echt- und Testsystem) und auf Wunsch `docker/.env`, und es hilft, wenn die Anwendung nicht mehr startet. Fremde Dateien im Zielordner des Moduls (z. B. vom Skript) lässt das Modul unberührt.

**Komplette Sicherung** mit `docker/backup.sh`: im laufenden Betrieb (konsistenter Abzug, der Dienst hält nicht an) je Datenbank-Dienst der Compose-Datei ein `pg_dump` (komprimiertes Format von `pg_dump`), auf Wunsch auch `docker/.env`, in einen Ordner `forga-JJJJ-MM-TT_HHMM`. Ältere Sicherungen über die Aufbewahrung hinaus löscht das Skript.

```bash
docker/backup.sh -f docker/compose.stages.yml -d /srv/backup/forga -k 30 --with-env
```

| Option | Bedeutung | Standard |
| --- | --- | --- |
| `-f` | Compose-Datei; gesichert werden alle Dienste, deren Name mit `db` beginnt (bei den Stufen `db-real` und `db-test`) | `docker/compose.yml` |
| `-d` | Zielordner | `./backup` |
| `-k` | Anzahl aufbewahrter Sicherungen | `30` |
| `--with-env` | `docker/.env` mitsichern (Passwörter, `FORGA_SECRET_KEY`) | aus |
| `--encrypt` | jede Datei beim Schreiben mit `openssl` verschlüsseln (AES-256, Schlüssel aus der Passphrase mit PBKDF2, 600 000 Runden; Dateien `*.enc`), es liegt nie eine unverschlüsselte Kopie im Zielordner. Passphrase (mindestens 12 Zeichen) in `FORGA_BACKUP_PASSPHRASE` oder in der Datei aus `FORGA_BACKUP_PASSPHRASE_FILE` | aus |

Entschlüsseln: `openssl enc -d -aes-256-cbc -pbkdf2 -iter 600000 -in db-real.dump.enc -out db-real.dump` (fragt nach der Passphrase). Die Passphrase gehört getrennt von den Sicherungen in den Passwortsafe.

**Regelmäßig**, z. B. nächtlich um 2:30 Uhr:

- Linux (Cron des Benutzers, der Docker bedienen darf; `crontab -e`):

 ```cron
 30 2 * * * /opt/f.orga/docker/backup.sh -f docker/compose.stages.yml -d /srv/backup/forga -k 30 --with-env >> /var/log/forga-backup.log 2>&1
 ```

- macOS (Docker Desktop): eine LaunchAgent-Datei `~/Library/LaunchAgents/de.forga.backup.plist`, geladen mit `launchctl load ~/Library/LaunchAgents/de.forga.backup.plist`; sie läuft nur, solange der Benutzer angemeldet und Docker Desktop gestartet ist.

 ```xml
 <?xml version="1.0" encoding="UTF-8"?>
 <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
 <plist version="1.0"><dict>
 <key>Label</key><string>de.forga.backup</string>
 <key>ProgramArguments</key><array>
 <string>/bin/sh</string><string>-c</string>
 <string>PATH=/usr/local/bin:/opt/homebrew/bin:$PATH /Pfad/zu/f.orga/docker/backup.sh -f docker/compose.stages.yml -d "$HOME/Backups/forga" -k 30 --with-env</string>
 </array>
 <key>StartCalendarInterval</key><dict><key>Hour</key><integer>2</integer><key>Minute</key><integer>30</integer></dict>
 <key>StandardOutPath</key><string>/tmp/forga-backup.log</string>
 <key>StandardErrorPath</key><string>/tmp/forga-backup.log</string>
 </dict></plist>
 ```

Der Zielordner sollte auf einem anderen Datenträger liegen als die Docker-Volumes, mit einer weiteren Kopie außer Haus (z. B. verschlüsseltes NAS oder Cloud-Speicher der Feuerwehr). Ein Abzug lässt sich auch einzeln von Hand erstellen: `docker compose -f docker/compose.stages.yml exec -T db-real pg_dump -U forga -d forga -Fc > forga-real.dump`.

Die Abzüge enthalten personenbezogene Daten und Gesundheitsdaten (Atemschutz-Tauglichkeit): Sicherungsziel verschlüsselt und nur für Berechtigte zugänglich ablegen, eine Kopie außerhalb des Gebäudes halten.

**Wiederherstellen** (ersetzt den aktuellen Stand vollständig):

```bash
F=docker/compose.stages.yml
docker compose -f $F stop forga-real
docker compose -f $F exec -T db-real dropdb -U forga forga
docker compose -f $F exec -T db-real createdb -U forga forga
docker compose -f $F exec -T db-real pg_restore -U forga -d forga --no-owner < /srv/backup/forga/forga-2026-10-28_0230/db-real.dump
docker compose -f $F start forga-real
```

Ein Abzug enthält die Versionstabelle des Rust-Migrators (`public.forga_schema_migrations`, im Manifest `schemaVersion`); beim Start spielt der Migrator fehlende Dateien ein. Damit lässt sich ein Abzug mit einem neueren Image wiederherstellen, nicht umgekehrt. Abzüge vom Nest-Server und von Rust-Ständen vor dem Migrator tragen die Tabelle nicht: Bei einer Wiederherstellung in die laufende Datenbank (`clean`) wird die vorhandene Versionstabelle gelöscht, der Migrator übernimmt den Bestand beim Start nur, wenn der Abzug genau den Stand der 18 Migrationen hat. Ältere Stände lassen sich nicht mehr hochmigrieren (`migration.databaseTooOld`), der Start bricht mit einer Meldung ab und die vorige Datenbank liegt wie oben beschrieben zum Rücktausch bereit. Die Wiederherstellung sollte gelegentlich geprüft werden, am einfachsten ins Testsystem (`db-test`/`forga-test` statt `db-real`/`forga-real`).

**Größe:** Anhänge machen den größten Teil aus (bei etwa 300 Einsätzen im Jahr mit je fünf Fotos zu 2 MB rund 3 GB im Jahr); die übrigen Daten bleiben im Bereich weniger hundert MB.

## Einschränkungen des aktuellen Stands

- HTTPS gibt es nur über den optionalen Dienst Caddy oder einen eigenen Reverse Proxy; ohne ihn gehört der Stack nicht ins Internet.
- Die Datensicherung des Moduls sichert nur in einen Ordner (bzw. ein auf dem Host eingebundenes NAS), nicht direkt in S3 oder WebDAV; `docker/.env` sichert nur `docker/backup.sh` (siehe [Datensicherung](#datensicherung)).
- `docker/compose.dev.yml` (Entwicklung) verbindet sich weiter als Superuser `forga`; nur die Compose-Dateien für den Betrieb nutzen `forga_app`.
