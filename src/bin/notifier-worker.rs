//! Worker binary.
//!
//! Loads configuration, connects to Postgres, starts the claim/retry loop with
//! the registered channel drivers, and serves readiness probes. Every delivery
//! channel (webhook, Discord, email, SMS) has a driver here. The registry stays
//! channel-scoped, so a delivery is only claimed when this worker can send it.

use std::sync::Arc;

use anyhow::Context;
use notifier::{
    api::{self, AppState},
    auth::AuthRegistry,
    config::{Config, Role},
    db,
    metrics::{MetricsHub, hostname, prom::PrometheusSink},
    providers::{
        DriverRegistry, discord::DiscordDriver, email::EmailDriver, sms::SmsDriver,
        webhook::WebhookDriver,
    },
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

    let host = hostname();
    let metrics = MetricsHub::new(vec![Arc::new(
        PrometheusSink::new(Role::Worker.as_str(), &host).context("metrics setup failed")?,
    )]);

    let health_addr = config.worker.health_addr()?;
    let health_app = api::health_router(AppState::with_metrics(
        config.clone(),
        pool.clone(),
        Role::Worker,
        Arc::new(AuthRegistry::empty()),
        metrics.clone(),
    ));
    let health_listener = TcpListener::bind(health_addr)
        .await
        .with_context(|| format!("cannot bind worker health address {health_addr}"))?;
    tracing::info!(%health_addr, "worker health probes listening");

    let worker = Arc::new(Worker::with_metrics(
        config.clone(),
        pool.clone(),
        worker_id,
        DriverRegistry::new(vec![
            Arc::new(WebhookDriver::new()),
            Arc::new(DiscordDriver::new()),
            Arc::new(EmailDriver::new()),
            Arc::new(SmsDriver::new()),
        ]),
        metrics,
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
