# Nest→Rust Parity – Status

Canonical working notes: [`local/rust-port/STATUS.md`](../local/rust-port/STATUS.md).

`security.mfaEnabled` remains intentionally **false** in Rust (Nest Zod default is `true`).

## Zuletzt angepasst

- Settings: SMTP-/OIDC-Secrets bei `set_section`/`PUT` als `enc:`+AES-GCM; Bootstrap-Nachverschlüsselung; Register-Measures mit Unlesbar-Warnung und `mailHealthWithoutNames`. MFA-Default bleibt **aus**.
- Listen-Export-Audit `lists.exported`: echte Filter-`params`, Zweck-`key` und optional `purposeNote` (Nest-Parity).
- Backup `GET /settings`: `passphraseUnreadable` wie Nest (Ciphertext vorhanden, Entschlüsselung fehlgeschlagen).
- Incidents `return`: Nest-`tellAuthor` (Mail + `incidents.author-notified`, Art. 18 skip).
- Backup: Nest-`notifyFailure` bei `notify.onFailure` (`backup.failure-notified`).
- Incidents/Atemschutz: Art.-18-Filter über `forga_core::privacy` (authors, previous-crew, remind, notify_red).
- Onboarding `module:*`: Nest-`label` (settings-nav) und exakte Settings-Map-Keys für `done`.
- Personen-GET: sensitives Leseprotokoll über `access_log::record` (kein Eigenzugriff; Impersonation = Admin).
- Privacy-Leseprotokoll: Filter/`areaLabel` wie Nest (`users[].name`, Areas mit `key`/`label`).
- Import-Mapping-DELETE schreibt Historie für `core.import_mapping`.
