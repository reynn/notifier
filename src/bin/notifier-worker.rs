//! Worker binary.
//!
//! Loads configuration, connects to Postgres, starts the claim/retry loop, and
//! serves readiness probes. Provider drivers arrive in later phases; an empty
//! registry keeps the claim loop idle so a driverless worker cannot dead-letter
//! every delivery.

use std::sync::Arc;

use anyhow::Context;
use notifier::{
    api::{self, AppState},
    auth::AuthRegistry,
    config::{Config, Role},
    db,
    providers::{DriverRegistry, discord::DiscordDriver, webhook::WebhookDriver},
    queue::Worker,
    shutdown, telemetry,
};
use tokio::{net::TcpListener, sync::watch};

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

    let worker = Arc::new(Worker::new(
        config.clone(),
        pool.clone(),
        worker_id,
        DriverRegistry::new(vec![
            Arc::new(WebhookDriver::new()),
            Arc::new(DiscordDriver::new()),
        ]),
    ));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let worker_handle = tokio::spawn(async move { worker.run(shutdown_rx).await });

    let server_result = tokio::select! {
        result = axum::serve(health_listener, health_app) => {
            result.context("worker health server failed")
        }
        _ = shutdown::signal() => Ok(()),
    };

    let _ = shutdown_tx.send(true);
    match worker_handle.await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::error!(error = %err, "worker loop failed"),
        Err(err) => tracing::error!(error = %err, "worker task failed"),
    }

    pool.close().await;
    tracing::info!("notifier-worker stopped");
    server_result
}
