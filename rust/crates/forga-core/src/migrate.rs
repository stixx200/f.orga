//! Schema migrator of the Rust server: applies the numbered SQL files of `migrations/` to the database.
//!
//! Version 1 is the baseline (`0001_baseline.sql`, the schema the 18 migrations of the former Nest server produce). The
//! applied versions are kept in `public.forga_schema_migrations` (version, name, SHA-256 checksum, time). One start:
//!
//! 1. **Empty database** (none of the f.orga schemas): baseline and every later file, the baseline in one transaction
//!    together with the version table.
//! 2. **Database of the Nest server** (all schemas, no version table): only when `public.forga_migrations` lists exactly
//!    the 18 known migrations. Nothing changes, version 1 is recorded as applied (`adopted`). Other lists end in an error:
//!    fewer names `migration.databaseTooOld`, anything else `migration.unknownState`.
//! 3. **Database with version table**: the files that are not applied yet, each in its own transaction. A changed
//!    checksum of an applied file (`migration.checksumMismatch`) or a version this binary does not know
//!    (`migration.databaseNewer`) stops the start.
//!
//! A session advisory lock keeps two starting instances from migrating at the same time. The old table
//! `public.forga_migrations` is never touched.

use std::collections::BTreeSet;
use std::fmt;

use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, Row};

/// The baseline: schemas, tables, sequences, constraints and indexes as of the last Nest migration.
pub const BASELINE_SQL: &str = include_str!("../migrations/0001_baseline.sql");

/// Scheduled calendar imports (`core.import_schedule`).
pub const IMPORT_SCHEDULE_SQL: &str = include_str!("../migrations/0002_import_schedule.sql");

/// Saved imports with schedule and optional deletion (`core.saved_import`, `core.saved_import_entry`).
pub const SAVED_IMPORT_SQL: &str = include_str!("../migrations/0003_saved_import.sql");

/// Version 4: incidents can be excluded from the statistics.
pub const INCIDENT_STATISTICS_EXCLUDED_SQL: &str = include_str!("../migrations/0004_incident_statistics_excluded.sql");
/// Personal access tokens (`core.api_token.kind`, right `core.tokens.personal`).
pub const PERSONAL_ACCESS_TOKEN_SQL: &str = include_str!("../migrations/0006_personal_access_token.sql");

/// Release of the incident for billing (`incidents.incident.billing_released_*`), reports `released-billing` become
/// `released-compensation`.
pub const INCIDENT_BILLING_RELEASE_SQL: &str = include_str!("../migrations/0005_incident_billing_release.sql");

/// Module `mcp`: registered as inactive.
pub const MCP_SQL: &str = include_str!("../migrations/0007_mcp.sql");

/// The cost-recovery assessment of an incident (`cost_recovery.incident_assessment`) replaces the chargeable mark of the incident.
pub const INCIDENT_ASSESSMENT_SQL: &str = include_str!("../migrations/0008_incident_assessment.sql");

/// A numbered migration file.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: i32,
    pub name: &'static str,
    pub sql: &'static str,
}

/// All migrations of this binary in order. A new file `NNNN_name.sql` in `migrations/` is added here.
pub const MIGRATIONS: &[Migration] = &[
    Migration { version: 1, name: "baseline", sql: BASELINE_SQL },
    Migration { version: 2, name: "import_schedule", sql: IMPORT_SCHEDULE_SQL },
    Migration { version: 3, name: "saved_import", sql: SAVED_IMPORT_SQL },
    Migration { version: 4, name: "incident_statistics_excluded", sql: INCIDENT_STATISTICS_EXCLUDED_SQL },
    Migration { version: 5, name: "incident_billing_release", sql: INCIDENT_BILLING_RELEASE_SQL },
    Migration { version: 6, name: "personal_access_token", sql: PERSONAL_ACCESS_TOKEN_SQL },
    Migration { version: 7, name: "mcp", sql: MCP_SQL },
    Migration { version: 8, name: "incident_assessment", sql: INCIDENT_ASSESSMENT_SQL },
];

/// The schemas of core and modules (schema name = module ID with `_`).
pub const APPLICATION_SCHEMAS: &[&str] = &[
    "backup",
    "clothing",
    "compensation",
    "core",
    "cost_recovery",
    "duty_officer",
    "equipment",
    "incidents",
    "info_terminal",
    "masterdata",
    "mp_feuer",
    "personal",
    "privacy",
    "promotions",
    "respiratory_protection",
    "training",
];

/// The 18 migrations of the Nest server as recorded in `public.forga_migrations` (`<module>/<class>`): the last state
/// of a database this migrator takes over.
pub const LEGACY_MIGRATIONS: &[&str] = &[
    "core/Migration20261123192857_initial",
    "core/Migration20261201050624_attachment_source",
    "masterdata/Migration20261123192859_initial",
    "incidents/Migration20261123192902_initial",
    "training/Migration20261123192904_initial",
    "respiratory-protection/Migration20261123192906_initial",
    "compensation/Migration20261123192908_initial",
    "equipment/Migration20261123192910_initial",
    "cost-recovery/Migration20261123192912_initial",
    "promotions/Migration20261123192914_initial",
    "clothing/Migration20261123192916_initial",
    "clothing/Migration20261204141354_swap_for",
    "duty-officer/Migration20261123192919_initial",
    "info-terminal/Migration20261123192921_initial",
    "mp-feuer/Migration20261123192923_initial",
    "backup/Migration20261123192925_initial",
    "privacy/Migration20261123192927_initial",
    "personal/Migration20261123192930_initial",
];

/// Key of the advisory lock ("forga_mi").
const LOCK_KEY: i64 = 0x666f_7267_615f_6d69;

/// What a run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// `fresh`, `adopted`, `upgraded` or `current`.
    pub kind: &'static str,
    /// Highest applied version after the run.
    pub version: i32,
    /// Versions applied by this run (for `adopted` the baseline is recorded, not executed).
    pub applied: Vec<i32>,
}

/// An error with a code the operator can search for.
#[derive(Debug)]
pub struct MigrationError {
    pub code: &'static str,
    pub detail: String,
}

impl fmt::Display for MigrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for MigrationError {}

impl From<sqlx::Error> for MigrationError {
    fn from(error: sqlx::Error) -> Self {
        Self::new("migration.database", error.to_string())
    }
}

impl MigrationError {
    fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self { code, detail: detail.into() }
    }
}

/// SHA-256 of the migration text as hex.
pub fn checksum(sql: &str) -> String {
    Sha256::digest(sql.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Brings the database to the newest version with the migrations of this binary.
pub async fn run(database_url: &str) -> Result<Report, MigrationError> {
    run_with(database_url, MIGRATIONS, LEGACY_MIGRATIONS, APPLICATION_SCHEMAS).await
}

/// Like [`run`] with the lists given (for tests with their own migrations).
pub async fn run_with(
    database_url: &str,
    migrations: &[Migration],
    legacy: &[&str],
    schemas: &[&str],
) -> Result<Report, MigrationError> {
    let mut conn = PgConnection::connect(database_url).await?;
    sqlx::query("select pg_advisory_lock($1)").bind(LOCK_KEY).execute(&mut conn).await?;
    let result = run_locked(&mut conn, migrations, legacy, schemas).await;
    let _ = sqlx::query("select pg_advisory_unlock($1)").bind(LOCK_KEY).execute(&mut conn).await;
    let _ = conn.close().await;
    result
}

async fn run_locked(
    conn: &mut PgConnection,
    migrations: &[Migration],
    legacy: &[&str],
    schemas: &[&str],
) -> Result<Report, MigrationError> {
    let baseline = migrations
        .first()
        .filter(|m| m.version == 1)
        .ok_or_else(|| MigrationError::new("migration.noBaseline", "the first migration must be version 1"))?;
    let present = present_schemas(conn, schemas).await?;
    let has_table = table_exists(conn, "public.forga_schema_migrations").await?;

    let mut kind = "current";
    let mut applied = Vec::new();

    if has_table {
        if present.len() != schemas.len() {
            return Err(MigrationError::new(
                "migration.unknownState",
                format!("the version table exists but the schemas {} are missing", missing(schemas, &present).join(", ")),
            ));
        }
    } else if present.is_empty() {
        // Empty database: version table and baseline in one transaction.
        let mut tx = conn.begin().await?;
        create_version_table(&mut tx).await?;
        sqlx::raw_sql(baseline.sql).execute(&mut *tx).await.map_err(|e| {
            MigrationError::new("migration.failed", format!("{} {}: {e}", baseline.version, baseline.name))
        })?;
        record(&mut tx, baseline).await?;
        tx.commit().await?;
        kind = "fresh";
        applied.push(1);
    } else {
        if present.len() != schemas.len() {
            return Err(MigrationError::new(
                "migration.unknownState",
                format!("some f.orga schemas exist, {} are missing", missing(schemas, &present).join(", ")),
            ));
        }
        adopt(conn, baseline, legacy).await?;
        kind = "adopted";
        applied.push(1);
    }

    // Every file after the baseline (and the check of the applied ones).
    let rows = sqlx::query("select version, checksum from public.forga_schema_migrations order by version")
        .fetch_all(&mut *conn)
        .await?;
    let known: BTreeSet<i32> = migrations.iter().map(|m| m.version).collect();
    let mut done: BTreeSet<i32> = BTreeSet::new();
    for row in &rows {
        let version: i32 = row.get("version");
        let stored: String = row.get("checksum");
        let Some(migration) = migrations.iter().find(|m| m.version == version) else {
            return Err(MigrationError::new(
                "migration.databaseNewer",
                format!("the database has version {version}, this server knows up to {}", known.iter().next_back().copied().unwrap_or(0)),
            ));
        };
        if stored != checksum(migration.sql) {
            return Err(MigrationError::new(
                "migration.checksumMismatch",
                format!("{} {} was changed after it was applied", migration.version, migration.name),
            ));
        }
        done.insert(version);
    }
    for migration in migrations.iter().filter(|m| !done.contains(&m.version)) {
        let mut tx = conn.begin().await?;
        sqlx::raw_sql(migration.sql).execute(&mut *tx).await.map_err(|e| {
            MigrationError::new("migration.failed", format!("{} {}: {e}", migration.version, migration.name))
        })?;
        record(&mut tx, migration).await?;
        tx.commit().await?;
        applied.push(migration.version);
        if kind == "current" {
            kind = "upgraded";
        }
        tracing::info!(version = migration.version, name = migration.name, "migration applied");
    }
    let version = migrations.iter().map(|m| m.version).max().unwrap_or(1);
    Ok(Report { kind, version, applied })
}

/// A database the Nest server migrated: only if its record lists exactly the known migrations.
async fn adopt(conn: &mut PgConnection, baseline: &Migration, legacy: &[&str]) -> Result<(), MigrationError> {
    if !table_exists(conn, "public.forga_migrations").await? {
        return Err(MigrationError::new(
            "migration.unknownState",
            "the f.orga schemas exist but there is no record of migrations (public.forga_migrations)",
        ));
    }
    let names: Vec<String> = sqlx::query_scalar("select name from public.forga_migrations").fetch_all(&mut *conn).await?;
    let names: BTreeSet<&str> = names.iter().map(String::as_str).collect();
    let expected: BTreeSet<&str> = legacy.iter().copied().collect();
    if names != expected {
        let unknown: Vec<&&str> = names.difference(&expected).collect();
        if unknown.is_empty() {
            return Err(MigrationError::new(
                "migration.databaseTooOld",
                format!(
                    "the database is at an older state ({} of {} migrations); start the last release of the Nest server once to bring it up to date",
                    names.len(),
                    expected.len()
                ),
            ));
        }
        return Err(MigrationError::new(
            "migration.unknownState",
            format!("the record of migrations lists unknown entries (e.g. {})", unknown[0]),
        ));
    }
    let mut tx = conn.begin().await?;
    create_version_table(&mut tx).await?;
    sqlx::query("insert into public.forga_schema_migrations (version, name, checksum) values ($1, $2, $3)")
        .bind(baseline.version)
        .bind(format!("{} (taken over from the Nest migrations)", baseline.name))
        .bind(checksum(baseline.sql))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

async fn create_version_table(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<(), MigrationError> {
    sqlx::query(
        "create table public.forga_schema_migrations (
           version integer primary key,
           name text not null,
           checksum text not null,
           applied_at timestamptz not null default now()
         )",
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn record(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, migration: &Migration) -> Result<(), MigrationError> {
    sqlx::query("insert into public.forga_schema_migrations (version, name, checksum) values ($1, $2, $3)")
        .bind(migration.version)
        .bind(migration.name)
        .bind(checksum(migration.sql))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn present_schemas(conn: &mut PgConnection, schemas: &[&str]) -> Result<Vec<String>, MigrationError> {
    let wanted: Vec<String> = schemas.iter().map(|s| (*s).to_string()).collect();
    Ok(sqlx::query_scalar("select nspname::text from pg_namespace where nspname = any($1) order by 1")
        .bind(&wanted)
        .fetch_all(conn)
        .await?)
}

async fn table_exists(conn: &mut PgConnection, name: &str) -> Result<bool, MigrationError> {
    Ok(sqlx::query_scalar::<_, bool>("select to_regclass($1) is not null")
        .bind(name)
        .fetch_one(conn)
        .await?)
}

fn missing<'a>(schemas: &[&'a str], present: &[String]) -> Vec<&'a str> {
    schemas.iter().copied().filter(|s| !present.iter().any(|p| p == s)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_is_sha256_hex() {
        assert_eq!(checksum("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn schemas_match_the_baseline() {
        let declared: BTreeSet<String> = BASELINE_SQL
            .lines()
            .filter_map(|l| l.strip_prefix("CREATE SCHEMA "))
            .map(|s| s.trim_end_matches(';').to_string())
            .collect();
        let known: BTreeSet<String> = APPLICATION_SCHEMAS.iter().map(|s| (*s).to_string()).collect();
        assert_eq!(declared, known);
    }

    #[test]
    fn versions_are_consecutive() {
        for (index, migration) in MIGRATIONS.iter().enumerate() {
            assert_eq!(migration.version, index as i32 + 1, "migration {} out of order", migration.name);
        }
    }

    /// The list of the Nest migrations equals the files in the repository (as long as the Nest code exists).
    #[test]
    fn legacy_list_matches_the_nest_migrations() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let mut found: BTreeSet<String> = BTreeSet::new();
        let mut dirs = vec![("core".to_string(), root.join("libs/core/core-api/src/migrations"))];
        if let Ok(modules) = std::fs::read_dir(root.join("modules")) {
            for module in modules.flatten() {
                let id = module.file_name().to_string_lossy().to_string();
                dirs.push((id.clone(), module.path().join(format!("{id}-api/src/migrations"))));
            }
        }
        for (module, dir) in dirs {
            let Ok(files) = std::fs::read_dir(dir) else { continue };
            for file in files.flatten() {
                let name = file.file_name().to_string_lossy().to_string();
                if let Some(stem) = name.strip_suffix(".ts").filter(|s| s.starts_with("Migration")) {
                    found.insert(format!("{module}/{stem}"));
                }
            }
        }
        if found.is_empty() {
            return; // The Nest code is gone: the list is history.
        }
        let known: BTreeSet<String> = LEGACY_MIGRATIONS.iter().map(|s| (*s).to_string()).collect();
        assert_eq!(found, known);
    }
}
