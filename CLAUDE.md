# f.orga – Hinweise für die Arbeit im Repository

- **Code englisch:** Bezeichner, Kommentare, Datei- und Ordnernamen, API-Pfade, Datenbank-Schemas und -Tabellen, Berechtigungs-IDs und Testnamen. Keine deutschen Bezeichner im Code.
- **Oberfläche zweisprachig (de/en):** Jede sichtbare Zeichenkette läuft über einen Übersetzungsschlüssel mit Einträgen für `de` und `en`.
  - Module liefern ihre Texte in `defineWebModule({ translations })`.
  - Gemeinsame Texte und Fehlercodes stehen im Namespace `common` (`libs/web/web-sdk/src/lib/common.i18n.ts`).
  - Texte vom Server (Manifest-Namen, Navigation, Berechtigungen) sind `LocalizedText` `{ de, en }`.
  - Der Server liefert Fehlercodes (`{ code }`), keine fertigen Meldungen.
- **Dokumentation deutsch:** Sie beschreibt immer den aktuellen Stand, ohne Änderungsverlauf.
  - Die Bedienungsanleitung steht im [GitHub-Wiki](https://github.com/stixx200/f.orga/wiki); `dokumentation/technik/` ist die strukturelle Dokumentation (Architektur, Schnittstellen, Betrieb, Entwicklung).
  - Offenes steht in GitHub Issues, nicht in einem `geplant/`-Ordner.
  - Fachbegriff ↔ Code-Begriff steht im Glossar in `dokumentation/technik/glossar.md`.
- **Gestaltung:** Theme in `libs/web/web-ui`, Hinweise in `../Stil.md`.
- **Modul-IDs:** `core`, `masterdata`, `incidents`, `training`, `respiratory-protection`, `compensation`, `equipment`, `cost-recovery`, `promotions`, `clothing`, `duty-officer`, `info-terminal`, `mp-feuer`, `backup`, `privacy`, `personal`, `mcp`.
  - Die ID ist Präfix der Berechtigungen und der API-Pfade (`/api/<id>/…`).
  - Das Datenbankschema heißt wie die ID, mit `_` statt `-`.
- **Modulgrenzen:** Das Backend ist der Rust-Server (`rust/`, ein Crate je Modul). TypeScript gibt es für Frontend, Verträge und Werkzeuge. Module importieren voneinander nur `*-contracts`-Pakete. Verträge (Zod) liegen in `*-contracts` und werden vom Frontend und von den Integrationstests genutzt. Geprüft wird das mit `tools/module-boundaries.mjs` über die Nx-Tags `scope:*` und `type:*`.
- **ESM:** Die `*-contracts`-Bibliotheken sind ESM (`nodenext`). Relative Importe enden auf `.js`.
- **Historie:** Jede Änderung an einer historisierten Tabelle schreibt im Rust-Modul über `forga_core::history::record_created`/`record_updated`/`record_deleted` in derselben Transaktion einen Eintrag nach `core.history`. Neue historisierte Tabellen meldet das Modul mit `history_api::register_permission` in seinem `register_history()`, damit der Verlauf lesbar wird.
- **Migrationen:** Rust besitzt das Schema. Es liegt in nummerierten SQL-Dateien (`rust/crates/forga-core/migrations`: `0001_baseline.sql`, danach `0002_…`); der Migrator (`migrate.rs`) spielt sie beim Start ein und führt die Versionen in `public.forga_schema_migrations`.
  - Jede Schemaänderung ist eine neue Datei, von Hand geschrieben und in `MIGRATIONS` (`migrate.rs`) eingetragen. `0001` und jede ausgelieferte Datei werden nie geändert (Prüfsumme).
  - Entwicklungsdatenbank zurücksetzen: Datenbank neu anlegen (`docker compose -f docker/compose.dev.yml down -v`), Server starten (der Migrator baut das Schema), danach `pnpm run seed`.
- **Vor jedem Commit:** `pnpm run check` (Lint, Modulgrenzen, Typprüfung, Unit- und Integrationstests, Build) und für Änderungen in `rust/` zusätzlich `cargo test --locked` im Ordner `rust`.

<!-- nx configuration start-->
<!-- Leave the start & end comments to automatically receive updates. -->

# General Guidelines for working with Nx

- For navigating/exploring the workspace, invoke the `nx-workspace` skill first - it has patterns for querying projects, targets, and dependencies
- When running tasks (for example build, lint, test, e2e, etc.), always prefer running the task through `nx` (i.e. `nx run`, `nx run-many`, `nx affected`) instead of using the underlying tooling directly
- Prefix nx commands with the workspace's package manager (e.g., `pnpm nx build`, `npm exec nx test`) - avoids using globally installed CLI
- You have access to the Nx MCP server and its tools, use them to help the user
- For Nx plugin best practices, check `node_modules/@nx/<plugin>/PLUGIN.md`. Not all plugins have this file - proceed without it if unavailable.
- NEVER guess CLI flags - always check nx_docs or `--help` first when unsure

## Scaffolding & Generators

- For scaffolding tasks (creating apps, libs, project structure, setup), ALWAYS invoke the `nx-generate` skill FIRST before exploring or calling MCP tools

## When to use nx_docs

- USE for: advanced config options, unfamiliar flags, migration guides, plugin configuration, edge cases
- DON'T USE for: basic generator syntax (`nx g @nx/react:app`), standard commands, things you already know
- The `nx-generate` skill handles generator discovery internally - don't call nx_docs just to look up generator syntax

<!-- nx configuration end-->
