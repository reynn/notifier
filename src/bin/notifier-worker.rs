//! Worker binary.
//!
//! Phase 0: load configuration, connect to Postgres, expose readiness, and
//! wait for shutdown. The claim loop and dispatcher arrive in phase 3.

use std::sync::Arc;

use anyhow::Context;
use notifier::{
    api::{self, AppState},
    auth::AuthRegistry,
    config::{Config, Role},
    db, shutdown, telemetry,
};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    telemetry::init("notifier-worker");

    let config = Arc::new(Config::load().context("configuration rejected")?);
    tracing::info!(
        config = config.summary(Role::Worker),
        "configuration loaded"
    );

    for problem in config.readiness_problems(Role::Worker) {
        tracing::warn!(problem, "not ready");
    }

    let pool = db::connect(&config).await?;
    let worker_id = config.worker_id();
    tracing::info!(worker_id, "worker registered");

    let health_addr = config.worker.health_addr()?;
    let health_app = api::health_router(AppState::new(
        config.clone(),
        pool.clone(),
        Role::Worker,
        Arc::new(AuthRegistry::empty()),
    ));
    let health_listener = TcpListener::bind(health_addr)
        .await
        .with_context(|| format!("cannot bind worker health address {health_addr}"))?;
    tracing::info!(%health_addr, "worker health probes listening");

    tokio::select! {
        result = axum::serve(health_listener, health_app) => {
            result.context("worker health server failed")?;
        }
        _ = shutdown::signal() => {}
    }

    pool.close().await;
    tracing::info!("notifier-worker stopped");
    Ok(())
}
