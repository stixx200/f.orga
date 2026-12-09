use std::collections::HashMap;

use forga_core::import_run::ImportRunners;
use forga_core::{router, Config, Db};
use forga_module_backup::routes as backup_routes;
use forga_module_clothing::routes as clothing_routes;
use forga_module_compensation::routes as compensation_routes;
use forga_module_cost_recovery::routes as cost_recovery_routes;
use forga_module_duty_officer::routes as duty_officer_routes;
use forga_module_equipment::routes as equipment_routes;
use forga_module_incidents::routes as incidents_routes;
use forga_module_info_terminal::routes as info_terminal_routes;
use forga_module_masterdata::routes as masterdata_routes;
use forga_module_mcp::{routes as mcp_routes, Dispatcher as McpDispatcher};
use forga_module_mp_feuer::routes as mp_feuer_routes;
use forga_module_personal::routes as personal_routes;
use forga_module_privacy::routes as privacy_routes;
use forga_module_promotions::routes as promotions_routes;
use forga_module_respiratory::routes as respiratory_routes;
use forga_module_training::routes as training_routes;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    // `forga-server backup info|decrypt <file>` reads backup files without a database or a running server.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("backup") {
        std::process::exit(forga_module_backup::cli::run(&args[1..]).await);
    }

    // The schema first. `forga-server migrate` and FORGA_MIGRATE_ONLY=1 only migrate and exit (they need nothing but
    // DATABASE_URL: no secret key, no setup token).
    let migrate_only = std::env::args().nth(1).as_deref() == Some("migrate")
        || std::env::var("FORGA_MIGRATE_ONLY").ok().as_deref() == Some("1");
    if migrate_only {
        let url = std::env::var("DATABASE_URL").map_err(|_| anyhow::anyhow!("DATABASE_URL is missing"))?;
        let report = forga_core::migrate::run(&url).await.map_err(|e| anyhow::anyhow!("{e}"))?;
        tracing::info!(kind = report.kind, version = report.version, applied = ?report.applied, "migrations done (migrate only), exiting");
        return Ok(());
    }
    let config = Config::from_env()?;
    let report = forga_core::migrate::run(&config.database_url)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    tracing::info!(kind = report.kind, version = report.version, applied = ?report.applied, "schema ready");
    let listen = config.listen.clone();
    let db = Db::connect(&config.database_url).await?;
    let auth = forga_core::auth::AuthState {
        db: db.clone(),
        config: std::sync::Arc::new(config.clone()),
    };
    let runners = ImportRunners::new(HashMap::from([
        (
            "masterdata.persons".to_string(),
            forga_module_masterdata::import_persons::runner(),
        ),
        (
            "masterdata.career".to_string(),
            forga_module_masterdata::import_career::runner(),
        ),
        (
            "incidents.personnel".to_string(),
            forga_module_incidents::import_personnel::runner(),
        ),
        (
            "duty-officer.roster".to_string(),
            forga_module_duty_officer::import_roster::runner(),
        ),
        (
            "cost-recovery.payments".to_string(),
            forga_module_cost_recovery::import_payments::runner(),
        ),
        (
            "clothing.inventory".to_string(),
            forga_module_clothing::import_inventory::runner(),
        ),
        (
            "equipment.inventory".to_string(),
            forga_module_equipment::import_inventory::runner(),
        ),
        (
            "respiratory-protection.examinations".to_string(),
            forga_module_respiratory::import_examinations::runner(),
        ),
        (
            "respiratory-protection.stress-exercises".to_string(),
            forga_module_respiratory::import_stress_exercises::runner(),
        ),
        (
            "training.sessions".to_string(),
            forga_module_training::import_sessions::runner(),
        ),
    ]));
    forga_core::saved_import::register_runners(runners.clone());
    // Domain event subscribers (Nest `onModuleInit` subscriptions); incidents publish after their commit.
    forga_module_compensation::register_events();
    forga_module_respiratory::register_events();
    forga_module_respiratory::register_fitness_lookup();
    forga_module_equipment::register_events();
    forga_module_duty_officer::register_events();
    forga_module_respiratory::register_jobs();
    forga_module_equipment::register_jobs();
    forga_core::core_digest::register_digest();
    forga_module_masterdata::register_digest();
    forga_module_clothing::register_digest();
    forga_module_training::register_digest();
    forga_module_compensation::register_digest();
    forga_module_cost_recovery::register_digest();
    forga_module_incidents::register_digest();
    forga_module_duty_officer::register_digest();
    forga_module_privacy::register_digest();
    forga_module_backup::register_digest();
    forga_module_backup::register_jobs();
    // PersonDataRegistry: describePerson + erasure/anonymise (access reports, Art. 17).
    forga_core::person_data::register_core();
    forga_module_masterdata::register_person_data();
    forga_module_privacy::register_person_data();
    forga_module_training::register_person_data();
    forga_module_respiratory::register_person_data();
    forga_module_promotions::register_person_data();
    forga_module_mp_feuer::register_person_data();
    forga_module_incidents::register_person_data();
    forga_module_equipment::register_person_data();
    forga_module_duty_officer::register_person_data();
    forga_module_compensation::register_person_data();
    forga_module_clothing::register_person_data();
    // Register of processing activities: processors / technical measures (Nest ProcessorRegistry / TechnicalMeasureRegistry).
    forga_core::register_meta::register_core_and_privacy();
    forga_module_backup::register_register_meta();
    // Third-party Art. 15/17 sources (L14).
    forga_module_incidents::register_third_party();
    forga_module_cost_recovery::register_third_party();
    // List templates (Nest ListRegistry).
    forga_module_cost_recovery::register_lists();
    forga_module_clothing::register_lists();
    forga_module_compensation::register_lists();
    forga_module_promotions::register_lists();
    forga_module_incidents::register_lists();
    forga_module_equipment::register_lists();
    forga_module_training::register_lists();
    forga_module_respiratory::register_lists();
    forga_module_masterdata::register_lists();
    // Audit reference resolvers (Nest AuditReferenceRegistry).
    forga_core::audit_references::register_core();
    forga_module_masterdata::register_audit_references();
    forga_module_privacy::register_audit_references();
    forga_module_incidents::register_audit_references();
    forga_module_training::register_audit_references();
    forga_module_equipment::register_audit_references();
    forga_module_cost_recovery::register_audit_references();
    forga_module_compensation::register_audit_references();
    forga_module_promotions::register_audit_references();
    forga_module_backup::register_audit_references();
    forga_module_info_terminal::register_audit_references();
    forga_module_mp_feuer::register_audit_references();
    // Global search / code sources (Nest SearchRegistry / CodeRegistry).
    forga_module_masterdata::register_search();
    forga_module_incidents::register_search();
    forga_module_cost_recovery::register_search();
    forga_module_equipment::register_search();
    forga_module_clothing::register_search();
    forga_module_training::register_search();
    // Full export / Art. 15 JSON (Nest ExportRegistry).
    forga_core::core_export::register_export();
    forga_module_masterdata::register_export();
    forga_module_incidents::register_export();
    forga_module_training::register_export();
    forga_module_equipment::register_export();
    forga_module_clothing::register_export();
    forga_module_cost_recovery::register_export();
    forga_module_compensation::register_export();
    forga_module_respiratory::register_export();
    forga_module_promotions::register_export();
    forga_module_duty_officer::register_export();
    forga_module_privacy::register_export();
    forga_module_mp_feuer::register_export();
    forga_module_privacy::register_notice_hooks();
    forga_module_privacy::register_onboarding();
    forga_module_privacy::register_access_areas();
    forga_core::history_api::register_core();
    forga_module_equipment::register_history_access();
    forga_module_masterdata::register_history();
    forga_module_clothing::register_history();
    forga_module_incidents::register_history();
    forga_module_training::register_history();
    forga_module_respiratory::register_history();
    forga_module_promotions::register_history();
    forga_module_privacy::register_history();
    forga_module_personal::register_history();
    forga_module_mp_feuer::register_history();
    forga_module_info_terminal::register_history();
    forga_module_duty_officer::register_history();
    forga_module_cost_recovery::register_history();
    forga_module_compensation::register_history();
    forga_module_equipment::register_attachments();
    forga_module_clothing::register_attachments();
    forga_module_masterdata::register_attachments();
    forga_module_incidents::register_attachments();
    forga_module_training::register_attachments();
    forga_module_privacy::register_attachments();
    if let Err(error) = forga_module_backup::bootstrap_restore(&auth).await {
        tracing::error!(?error, "backup restore bootstrap failed");
    }
    // Nest SettingsService.onApplicationBootstrap: encrypt plain SMTP/OIDC secrets (no history).
    if let Err(error) = forga_core::settings_change::encrypt_plain_secrets_on_bootstrap(
        &db.pool,
        config.secret_key.as_deref(),
    )
    .await
    {
        tracing::error!(?error, "settings secret bootstrap encryption failed");
    }
    // Nest privacy bootstrap: mark interrupted pending access reports failed (even if the hourly
    // purge scheduler is gated off for dual-run).
    if let Err(error) = forga_core::jobs::recover_interrupted_privacy_reports(&db, &config).await {
        tracing::error!(?error, "privacy interrupted-report recovery failed");
    }
    // Nest PrivacyRegister.onApplicationBootstrap: migrate legacy privacy.recipients into the register.
    if config.rust_modules.is_empty() || config.rust_modules.contains("privacy") {
        match forga_module_privacy::migrate_legacy_recipients(&db.pool).await {
            Ok(n) if n > 0 => tracing::info!(n, "migrated legacy privacy.recipients into register"),
            Ok(_) => {}
            Err(error) => tracing::error!(?error, "privacy legacy recipients migration failed"),
        }
    }
    // Nest MpFeuerRuns.onApplicationBootstrap: fail runs interrupted by a restart.
    if let Err(error) = forga_core::jobs::recover_interrupted_mp_feuer_runs(&db, &config).await {
        tracing::error!(?error, "mp-feuer interrupted-run recovery failed");
    }
    // Nest ModuleStateService.onApplicationBootstrap: add new template permissions once per module.
    match forga_core::module_grants::propagate_granted_templates(&db.pool).await {
        Ok(n) if n > 0 => tracing::info!(n, "propagated new module role-template permissions"),
        Ok(_) => {}
        Err(error) => tracing::error!(?error, "module granted_templates bootstrap failed"),
    }
    // Nest AuthService.onApplicationBootstrap: inactive users with null locked_at enter retention.
    match forga_core::auth::backfill_locked_at_on_bootstrap(&db.pool).await {
        Ok(n) if n > 0 => tracing::info!(n, "backfilled locked_at for inactive users"),
        Ok(_) => {}
        Err(error) => tracing::error!(?error, "locked_at bootstrap backfill failed"),
    }
    // Nest AuthService.onApplicationBootstrap: print/generate setup token when no users exist yet.
    auth.log_setup_token_if_required().await;
    // Background schedulers (Nest parity, gated by FORGA_*_SCHEDULER=off); AppState (db + config) is ready.
    let jobs = forga_core::jobs::spawn_all(db.clone(), std::sync::Arc::new(config.clone()));
    tracing::info!("background jobs enabled: {:?}", jobs.enabled_ids());
    let auth_for_ip = auth.clone();
    let mcp_dispatcher = McpDispatcher::new();
    let app = router(db.clone(), config)
        .merge(forga_core::jobs::health_routes(db, jobs.clone()))
        .merge(forga_core::mail::test_outbox_routes())
        .merge(forga_core::mail::test_event_routes(forga_core::events::EventContext::from(&auth)))
        .merge(axum::Router::new().route("/api/docs", axum::routing::get(forga_core::web_serving::docs_placeholder)).route("/api/docs/{*rest}", axum::routing::get(forga_core::web_serving::docs_placeholder)).with_state(auth.clone()))
        .merge(forga_core::core_reads::routes(auth.clone()))
        .merge(forga_core::core_admin::routes(auth.clone()))
        .merge(forga_core::personal_tokens::routes(auth.clone()))
        .merge(forga_core::mfa_enrolment::routes(auth.clone()))
        .merge(forga_core::assets_write::routes(auth.clone()))
        .merge(forga_core::modules_api::routes(auth.clone()))
        .merge(forga_core::audit_api::routes(auth.clone()))
        .merge(forga_core::attachments::routes(auth.clone()))
        .merge(forga_core::image_search::routes(auth.clone()))
        .merge(forga_core::data_api::routes(auth.clone()))
        .merge(forga_core::onboarding::routes(auth.clone()))
        .merge(forga_core::core_tasks::routes(auth.clone()))
        .merge(forga_core::history_api::routes(auth.clone()))
        .merge(forga_core::lists::routes(auth.clone()))
        .merge(forga_core::retention_http::routes(auth.clone()))
        .merge(forga_core::imports::routes(auth.clone(), runners.clone()))
        .merge(forga_core::saved_import::routes(auth.clone()))
        .merge(masterdata_routes(auth.clone()))
        .merge(equipment_routes(auth.clone()))
        .merge(clothing_routes(auth.clone()))
        .merge(training_routes(auth.clone()))
        .merge(respiratory_routes(auth.clone()))
        .merge(duty_officer_routes(auth.clone()))
        .merge(compensation_routes(auth.clone()))
        .merge(promotions_routes(auth.clone()))
        .merge(cost_recovery_routes(auth.clone()))
        .merge(incidents_routes(auth.clone()))
        .merge(backup_routes(auth.clone()))
        .merge(privacy_routes(auth.clone()))
        .merge(mp_feuer_routes(auth.clone(), runners))
        .merge(personal_routes(auth.clone()))
        .merge(info_terminal_routes(auth.clone()))
        .merge(mcp_routes(auth.clone(), mcp_dispatcher.clone()))
        // Nest `ModuleGateMiddleware`: 404 `{ code: "modules.inactive", module }` for inactive modules.
        // Non-module first segments (`core`, `docs`, `health`, …) pass through (never in inactiveIds).
        .layer(axum::middleware::from_fn_with_state(
            auth,
            forga_core::modules_api::module_gate_middleware,
        ))
        // Nest `MaintenanceMiddleware`: 503 `{ code: "maintenance", retryAfter }` during restore.
        .route_layer(axum::middleware::from_fn(forga_core::status_parity::apply_nest_status))
        .merge(forga_core::web_serving::fallback(std::env::var("FORGA_WEB_DIR").ok().filter(|d| !d.is_empty()).map(std::path::PathBuf::from)))
        .layer(axum::middleware::from_fn(forga_module_backup::maintenance_middleware))
        .method_not_allowed_fallback(forga_core::web_serving::method_not_allowed)
        .layer(axum::middleware::from_fn(forga_core::error::map_json_rejections))
        // Requests with a personal access token never reach administration and security endpoints.
        .layer(axum::middleware::from_fn(forga_core::personal_tokens::guard))
        .layer(axum::middleware::from_fn(forga_core::web_serving::run_changes_to_completion))
        .layer(axum::middleware::from_fn_with_state(auth_for_ip.clone(), forga_core::web_serving::client_ip_middleware))
        .layer(axum::middleware::from_fn_with_state(auth_for_ip.clone(), forga_core::web_serving::express_cookie_order))
        .layer(axum::middleware::from_fn(forga_core::web_serving::security_headers));

    // The MCP tools run through the finished application (all layers), so they see what the interface sees.
    mcp_dispatcher.set(app.clone());
    tracing::info!("f.orga (Rust) listening on http://{listen}");
    let listener = TcpListener::bind(&listen).await?;
// The module segment is normalised before routing (a layer on the router would run after the route matched).
    let app = tower::ServiceBuilder::new()
        .layer(tower::util::MapRequestLayer::new(forga_core::web_serving::normalize_module_segment))
        .service(app);
    axum::serve(
        listener,
        axum::ServiceExt::<axum::extract::Request>::into_make_service_with_connect_info::<std::net::SocketAddr>(app),
    )
    .await?;
    jobs.abort_all();
    Ok(())
}
