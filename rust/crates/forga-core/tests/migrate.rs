//! The schema migrator against a real PostgreSQL. Needs a superuser URL of the server (`FORGA_TEST_ADMIN_URL`, otherwise
//! `TEST_DATABASE_URL`); every test works in a database of its own and drops it afterwards. Without a URL the tests are
//! skipped (and say so).

use forga_core::migrate::{
    checksum, run, run_with, Migration, APPLICATION_SCHEMAS, BASELINE_SQL, LEGACY_MIGRATIONS, MIGRATIONS,
};
use sqlx::{Connection, PgConnection};

fn admin_url() -> Option<String> {
    std::env::var("FORGA_TEST_ADMIN_URL").or_else(|_| std::env::var("TEST_DATABASE_URL")).ok()
}

/// A scratch database that is dropped at the end of the test.
struct Scratch {
    admin: String,
    name: String,
}

impl Scratch {
    async fn new() -> Option<Self> {
        let admin = admin_url().or_else(|| {
            eprintln!("skipped: no FORGA_TEST_ADMIN_URL / TEST_DATABASE_URL");
            None
        })?;
        let name = format!("forga_migrate_test_{}", uuid::Uuid::now_v7().simple());
        let mut conn = PgConnection::connect(&admin).await.expect("admin connection");
        sqlx::query(sqlx::AssertSqlSafe(format!("create database {name}"))).execute(&mut conn).await.expect("create database");
        Some(Self { admin, name })
    }

    fn url(&self) -> String {
        let (base, _) = self.admin.rsplit_once('/').expect("database in the URL");
        let base = base.to_string();
        // Keep query parameters of the admin URL out of the way: the tests use plain URLs.
        format!("{base}/{}", self.name)
    }

    async fn connect(&self) -> PgConnection {
        PgConnection::connect(&self.url()).await.expect("scratch connection")
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).fetch_one(&mut self.connect().await).await.expect("count")
    }

    async fn exec(&self, sql: &str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(&mut self.connect().await).await.expect("exec");
    }

    async fn drop_database(self) {
        let mut conn = PgConnection::connect(&self.admin).await.expect("admin connection");
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!("drop database if exists {} with (force)", self.name))).execute(&mut conn).await;
    }
}

/// The record of the Nest server: `public.forga_migrations` with the names given.
async fn nest_record(db: &Scratch, names: &[&str]) {
    db.exec("create table public.forga_migrations (id serial primary key, name varchar(255), executed_at timestamptz default now())")
        .await;
    for name in names {
        db.exec(&format!("insert into public.forga_migrations (name) values ('{name}')")).await;
    }
}

#[tokio::test]
async fn empty_database_gets_the_baseline_and_runs_again_without_change() {
    let Some(db) = Scratch::new().await else { return };
    let first = run(&db.url()).await.expect("first run");
    assert_eq!((first.kind, first.version, first.applied.clone()), ("fresh", 7, vec![1, 2, 3, 4, 5, 6, 7]));
    for schema in APPLICATION_SCHEMAS {
        assert_eq!(db.count(&format!("select count(*) from pg_namespace where nspname = '{schema}'")).await, 1, "{schema}");
    }
    let list = APPLICATION_SCHEMAS.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(", ");
    assert_eq!(
        db.count(&format!("select count(*) from information_schema.tables where table_schema in ({list}) and table_type = 'BASE TABLE'")).await,
        97
    );
    let row: (i32, String) = sqlx::query_as("select version, checksum from public.forga_schema_migrations where version = 1")
        .fetch_one(&mut db.connect().await)
        .await
        .expect("record");
    assert_eq!(row, (1, checksum(BASELINE_SQL)));
    assert_eq!(db.count("select count(*) from core.import_schedule").await, 0);
    assert_eq!(db.count("select count(*) from core.saved_import").await, 0);
    let second = run(&db.url()).await.expect("second run");
    assert_eq!((second.kind, second.applied.len()), ("current", 0));
    assert_eq!(db.count("select count(*) from public.forga_schema_migrations").await, 7);
    db.drop_database().await;
}

#[tokio::test]
async fn existing_schedules_become_saved_imports_with_the_former_fixed_mapping() {
    let Some(db) = Scratch::new().await else { return };
    // The production state before the saved imports: migrations 1 and 2 with a schedule that already ran.
    run_with(&db.url(), &MIGRATIONS[..2], LEGACY_MIGRATIONS, APPLICATION_SCHEMAS).await.expect("state of production");
    db.exec(
        "insert into core.import_schedule (profile, enabled, rhythm, weekday, hour, url, display, configured_by, updated_at, last_run_at, last_trigger, last_status, last_counts)
         values ('duty-officer.roster', true, 'daily', 3, 5, 'encrypted-address', 'https://calendar.example.org/…', 'user-1', '2026-12-01T10:00:00Z', '2026-12-08T04:00:00Z', 'schedule', 'ok', '{\"create\":2}')",
    )
    .await;
    let report = run(&db.url()).await.expect("upgrade");
    assert_eq!((report.kind, report.version, report.applied.clone()), ("upgraded", 7, vec![3, 4, 5, 6, 7]));
    let row: (String, String, bool, bool, String, i16, i16, String, bool) = sqlx::query_as(
        "select name, profile, schedule_enabled, delete_missing, rhythm, weekday, hour, url, mapping->>'title' = 'SUMMARY' from core.saved_import",
    )
    .fetch_one(&mut db.connect().await)
    .await
    .expect("migrated row");
    assert_eq!(row, ("EvD-Dienst (iCal)".into(), "duty-officer.roster".into(), true, false, "daily".into(), 3, 5, "encrypted-address".into(), true));
    // The due check keeps its baseline: nothing is made up for and nothing runs twice.
    assert_eq!(db.count("select count(*) from core.saved_import where last_run_at = '2026-12-08T04:00:00Z' and updated_at = '2026-12-01T10:00:00Z' and last_status = 'ok'").await, 1);
    assert_eq!(db.count("select count(*) from core.saved_import_entry").await, 0);
    // The old table stays as it was.
    assert_eq!(db.count("select count(*) from core.import_schedule").await, 1);
    db.drop_database().await;
}

/// One incident with reports of the given statuses (the columns the schema requires, nothing else).
async fn insert_incident(db: &Scratch, number: &str, statuses: &[&str], locked_at: Option<&str>) {
    let incident = uuid::Uuid::now_v7();
    db.exec(&format!(
        "insert into incidents.incident (id, dispatch_number, alarm_keyword, alarmed_at, location)
         values ('{incident}', '{number}', 'F1', '2026-06-01T10:00:00Z', '{{}}')"
    ))
    .await;
    for (i, status) in statuses.iter().enumerate() {
        let locked = locked_at.map_or("null".to_string(), |at| format!("'{at}'"));
        db.exec(&format!(
            "insert into incidents.report (id, incident_id, department_id, number, status, locked, locked_at, alarmed_at, returned_at, weather, acknowledgements)
             values ('{}', '{incident}', 'dept-{i}', '{number}-{i}', '{status}', {}, {locked}, '2026-06-01T10:00:00Z', '2026-06-01T11:00:00Z', '{{}}', '{{}}')",
            uuid::Uuid::now_v7(),
            locked_at.is_some()
        ))
        .await;
    }
}

#[tokio::test]
async fn reports_released_for_billing_become_compensation_releases_and_complete_incidents_are_released() {
    let Some(db) = Scratch::new().await else { return };
    run_with(&db.url(), &MIGRATIONS[..4], LEGACY_MIGRATIONS, APPLICATION_SCHEMAS).await.expect("state before the change");
    // All reports released for billing: the incident is released as well, at the latest lock of its reports.
    insert_incident(&db, "A-1", &["released-billing", "released-billing"], Some("2026-06-02T08:00:00Z")).await;
    // Mixed: the incident is not released, only the billing reports convert.
    insert_incident(&db, "B-1", &["released-billing", "released-compensation"], Some("2026-06-03T08:00:00Z")).await;
    insert_incident(&db, "C-1", &["released-billing", "review"], None).await;
    // Billing release without a lock time: the time of the migration. An incident without reports stays open.
    insert_incident(&db, "D-1", &["released-billing"], None).await;
    insert_incident(&db, "E-1", &[], None).await;
    let report = run(&db.url()).await.expect("upgrade");
    assert_eq!((report.version, report.applied.clone()), (7, vec![5, 6, 7]));
    assert_eq!(db.count("select count(*) from incidents.report where status = 'released-billing'").await, 0);
    assert_eq!(db.count("select count(*) from incidents.report where status = 'released-compensation'").await, 6);
    assert_eq!(db.count("select count(*) from incidents.report where status = 'review'").await, 1);
    let released = |number: &str| format!("select count(*) from incidents.incident where dispatch_number = '{number}' and billing_released_at is not null");
    assert_eq!(db.count(&released("A-1")).await, 1);
    assert_eq!(
        db.count("select count(*) from incidents.incident where dispatch_number = 'A-1' and billing_released_at = '2026-06-02T08:00:00Z' and billing_released_by is null").await,
        1
    );
    for number in ["B-1", "C-1", "E-1"] {
        assert_eq!(db.count(&released(number)).await, 0, "{number}");
    }
    assert_eq!(db.count("select count(*) from incidents.incident where dispatch_number = 'D-1' and billing_released_at > now() - interval '1 hour'").await, 1);
    // The locks stay as they were.
    assert_eq!(db.count("select count(*) from incidents.report where locked").await, 4);
    db.drop_database().await;
}

#[tokio::test]
async fn personal_access_tokens_keep_the_service_tokens_and_give_standard_roles_the_right() {
    let Some(db) = Scratch::new().await else { return };
    run_with(&db.url(), &MIGRATIONS[..3], LEGACY_MIGRATIONS, APPLICATION_SCHEMAS).await.expect("state before");
    for (id, key, permissions) in [
        ("0190c0de-0000-7000-8000-000000000001", "'member'", r#"["masterdata.self"]"#),
        ("0190c0de-0000-7000-8000-000000000002", "'administrator'", r#"["*"]"#),
        ("0190c0de-0000-7000-8000-000000000003", "null", r#"["masterdata.self"]"#),
    ] {
        db.exec(&format!(
            "insert into core.role (id, name, template_key, permissions) values ('{id}', '{{\"de\":\"R\",\"en\":\"R\"}}', {key}, '{permissions}')"
        ))
        .await;
    }
    db.exec("insert into core.\"user\" (id, username, display_name, technical, active, version) values ('0190c0de-0000-7000-8000-0000000000a1', 'svc', 'svc', true, true, 1)").await;
    db.exec(
        "insert into core.api_token (id, name, user_id, scopes, prefix, hash, created_at) values ('0190c0de-0000-7000-8000-0000000000b1', 'svc', '0190c0de-0000-7000-8000-0000000000a1', '[]', 'forga_abcdef', 'h', now())",
    )
    .await;
    let report = run(&db.url()).await.expect("upgrade");
    assert_eq!((report.kind, report.applied.clone()), ("upgraded", vec![4, 5, 6, 7]));
    // Module `mcp` is registered as inactive.
    assert_eq!(db.count("select count(*) from core.module where id = 'mcp' and not active").await, 1);
    // A role from a template gets the right; the administrator holds it through `*`; a custom role stays as it is.
    assert_eq!(db.count("select count(*) from core.role where template_key = 'member' and permissions @> '[\"core.tokens.personal\"]'").await, 1);
    assert_eq!(db.count("select count(*) from core.role where permissions @> '[\"core.tokens.personal\"]'").await, 1);
    // The existing token stays a service token.
    assert_eq!(db.count("select count(*) from core.api_token where kind = 'service'").await, 1);
    db.drop_database().await;
}

#[tokio::test]
async fn database_of_the_nest_server_is_taken_over_without_change() {
    let Some(db) = Scratch::new().await else { return };
    // The schema as the Nest migrations left it: baseline plus their record.
    sqlx::raw_sql(BASELINE_SQL).execute(&mut db.connect().await).await.expect("baseline");
    nest_record(&db, LEGACY_MIGRATIONS).await;
    let tables = db.count("select count(*) from pg_class where relkind = 'r'").await;
    let report = run(&db.url()).await.expect("takeover");
    assert_eq!((report.kind, report.version, report.applied.clone()), ("adopted", 7, vec![1, 2, 3, 4, 5, 6, 7]));
    // The version table and the table of the second migration are new; the Nest record stays.
    assert_eq!(db.count("select count(*) from pg_class where relkind = 'r'").await, tables + 4);
    assert_eq!(db.count("select count(*) from public.forga_migrations").await, 18);
    assert_eq!(run(&db.url()).await.expect("again").kind, "current");
    db.drop_database().await;
}

#[tokio::test]
async fn unknown_or_older_states_stop_the_start() {
    let Some(db) = Scratch::new().await else { return };
    sqlx::raw_sql(BASELINE_SQL).execute(&mut db.connect().await).await.expect("baseline");
    // No record at all.
    assert_eq!(run(&db.url()).await.unwrap_err().code, "migration.unknownState");
    // An older state: one migration missing.
    nest_record(&db, &LEGACY_MIGRATIONS[..17]).await;
    assert_eq!(run(&db.url()).await.unwrap_err().code, "migration.databaseTooOld");
    // A state with an entry this binary does not know.
    db.exec("insert into public.forga_migrations (name) values ('core/Migration29990101000000_future')").await;
    assert_eq!(run(&db.url()).await.unwrap_err().code, "migration.unknownState");
    // Nothing was changed by the refused starts.
    assert_eq!(db.count("select count(*) from pg_class where relname = 'forga_schema_migrations'").await, 0);
    db.drop_database().await;
}

#[tokio::test]
async fn partial_schemas_and_missing_schemas_are_refused() {
    let Some(db) = Scratch::new().await else { return };
    db.exec("create schema core").await;
    assert_eq!(run(&db.url()).await.unwrap_err().code, "migration.unknownState");
    db.drop_database().await;

    let Some(db) = Scratch::new().await else { return };
    run(&db.url()).await.expect("fresh");
    db.exec("drop schema privacy cascade").await;
    assert_eq!(run(&db.url()).await.unwrap_err().code, "migration.unknownState");
    db.drop_database().await;
}

#[tokio::test]
async fn changed_checksum_and_newer_versions_stop_the_start() {
    let Some(db) = Scratch::new().await else { return };
    run(&db.url()).await.expect("fresh");
    db.exec("update public.forga_schema_migrations set checksum = 'changed' where version = 1").await;
    assert_eq!(run(&db.url()).await.unwrap_err().code, "migration.checksumMismatch");
    db.exec(&format!("update public.forga_schema_migrations set checksum = '{}' where version = 1", checksum(BASELINE_SQL))).await;
    db.exec("insert into public.forga_schema_migrations (version, name, checksum) values (99, 'future', 'x')").await;
    assert_eq!(run(&db.url()).await.unwrap_err().code, "migration.databaseNewer");
    db.drop_database().await;
}

#[tokio::test]
async fn later_files_are_applied_in_order_each_in_its_own_transaction() {
    let Some(db) = Scratch::new().await else { return };
    run_with(&db.url(), &MIGRATIONS[..1], LEGACY_MIGRATIONS, APPLICATION_SCHEMAS).await.expect("fresh");
    let second = Migration { version: 2, name: "probe", sql: "create table public.migrate_probe (id int primary key);" };
    let broken = Migration { version: 3, name: "broken", sql: "create table public.migrate_part (id int); select 1/0;" };
    let list = [MIGRATIONS[0], second];
    let report = run_with(&db.url(), &list, LEGACY_MIGRATIONS, APPLICATION_SCHEMAS).await.expect("second file");
    assert_eq!((report.kind, report.version, report.applied.clone()), ("upgraded", 2, vec![2]));
    assert_eq!(db.count("select count(*) from pg_class where relname = 'migrate_probe'").await, 1);
    // A failing file leaves nothing behind and is not recorded.
    let list = [MIGRATIONS[0], second, broken];
    let error = run_with(&db.url(), &list, LEGACY_MIGRATIONS, APPLICATION_SCHEMAS).await.unwrap_err();
    assert_eq!(error.code, "migration.failed");
    assert_eq!(db.count("select count(*) from pg_class where relname = 'migrate_part'").await, 0);
    assert_eq!(db.count("select count(*) from public.forga_schema_migrations").await, 2);
    // Repeated run with the same list: nothing to do.
    let again = run_with(&db.url(), &[MIGRATIONS[0], second], LEGACY_MIGRATIONS, APPLICATION_SCHEMAS).await.expect("again");
    assert_eq!((again.kind, again.applied.len()), ("current", 0));
    db.drop_database().await;
}

#[tokio::test]
async fn parallel_starts_migrate_once() {
    let Some(db) = Scratch::new().await else { return };
    let url = db.url();
    // Four starts at once, each with its own connection (the advisory lock lets one migrate, the others wait).
    let results = futuresx::future::join_all((0..4).map(|_| run(&url))).await;
    let kinds: Vec<&str> = results.iter().map(|r| r.as_ref().expect("run").kind).collect();
    assert_eq!(kinds.iter().filter(|k| **k == "fresh").count(), 1, "{kinds:?}");
    assert_eq!(kinds.iter().filter(|k| **k == "current").count(), 3, "{kinds:?}");
    assert_eq!(db.count("select count(*) from public.forga_schema_migrations").await, 7);
    db.drop_database().await;
}
