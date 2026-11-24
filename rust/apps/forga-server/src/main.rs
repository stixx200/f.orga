use forga_core::{router, Config, Db};
use forga_module_clothing::routes as clothing_routes;
use forga_module_equipment::routes as equipment_routes;
use forga_module_masterdata::routes as masterdata_routes;
use forga_module_respiratory::routes as respiratory_routes;
use forga_module_training::routes as training_routes;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    let config = Config::from_env()?;
    let listen = config.listen.clone();
    let db = Db::connect(&config.database_url).await?;
    let auth = forga_core::auth::AuthState {
        db: db.clone(),
        config: std::sync::Arc::new(config.clone()),
    };
    let app = router(db, config)
        .merge(forga_core::imports::routes(auth.clone()))
        .merge(masterdata_routes(auth.clone()))
        .merge(equipment_routes(auth.clone()))
        .merge(clothing_routes(auth.clone()))
        .merge(training_routes(auth.clone()))
        .merge(respiratory_routes(auth));

    tracing::info!("f.orga (Rust) listening on http://{listen}");
    let listener = TcpListener::bind(&listen).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
