mod api;
mod config;
mod db;
mod error;
mod fs;
mod licensing;
mod models;
mod state;
mod watcher;

use clap::Parser;
use config::Config;
use db::Database;
use fs::sandbox::RootManager;
use state::AppState;
use std::net::SocketAddr;
use tokio::sync::broadcast;
use tracing::{info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
use watcher::FileWatcher;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "kv_files=info,tower_http=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    // Load .env file if present
    let _ = dotenvy::dotenv();

    let config = Config::parse();
    info!("Starting KV Files v{}", env!("CARGO_PKG_VERSION"));

    // Ensure data directory exists
    std::fs::create_dir_all(&config.data_dir)?;
    let db_path = config.data_dir.join("kv_files.db");
    info!("SQLite database path: {}", db_path.display());

    let database = Database::new(&db_path)?;

    // Synchronize license key from environment variable (KV_LICENSE_KEY) or license.key file
    if let Err(e) = database
        .sync_license_from_file_or_env(config.license_key.as_deref())
        .await
    {
        warn!("Failed to synchronize license key: {}", e);
    }

    // Parse and initialize storage roots
    let roots_config = config.parse_roots();
    let root_manager = RootManager::new(roots_config)?;

    for (name, path) in root_manager.get_roots() {
        info!("Mounted storage root '{}' -> {}", name, path.display());
    }

    // Set up real-time event broadcasting channel
    let (tx, _) = broadcast::channel(100);

    // Start background inotify filesystem watcher without blocking HTTP startup
    let _watcher = if config.watch_enabled {
        match FileWatcher::start_with_limits(
            &root_manager,
            tx.clone(),
            config.watch_max_dirs,
            config.watch_max_depth,
        ) {
            Ok(w) => {
                info!(
                    "Inotify filesystem watcher initializing in background (max_dirs={}, max_depth={})",
                    config.watch_max_dirs, config.watch_max_depth
                );
                Some(w)
            }
            Err(e) => {
                warn!("Could not start inotify watcher: {}. Falling back without watcher.", e);
                None
            }
        }
    } else {
        info!("Inotify filesystem watcher disabled (KV_WATCH_ENABLED=false)");
        None
    };

    let state = AppState::new(database, root_manager, tx);
    let app = api::create_router(state);

    let addr: SocketAddr = format!("{}:{}", config.host, config.port).parse()?;
    info!("🚀 KV Files listening on http://{}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    info!("KV Files server shut down gracefully");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
        tracing::info!("Received Ctrl+C (SIGINT) signal");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
        tracing::info!("Received SIGTERM signal");
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
