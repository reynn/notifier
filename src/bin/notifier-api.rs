//! HTTP API binary.
//!
//! Phase 0: load configuration, connect to Postgres, and serve liveness and
//! readiness. Intake and admin routes arrive in later phases.

use std::sync::Arc;

use anyhow::Context;
use notifier::{
    api::{self, AppState},
    auth::AuthRegistry,
    config::{Config, Role},
    db,
    metrics::{MetricsHub, hostname, prom::PrometheusSink},
    shutdown, telemetry,
};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    telemetry::init("notifier-api");

    let config = Arc::new(Config::load().context("configuration rejected")?);
    tracing::info!(config = config.summary(Role::Api), "configuration loaded");

    for problem in config.readiness_problems(Role::Api) {
        tracing::warn!(problem, "not ready");
    }

    let auth = Arc::new(AuthRegistry::from_config(&config).context("authentication setup failed")?);
    if auth.is_empty() {
        tracing::warn!("no api tokens resolved; every request will be rejected");
    }

    let pool = db::connect(&config).await?;
    let bind = config.server.bind_addr()?;
    let host = hostname();
    let metrics = MetricsHub::new(vec![Arc::new(
        PrometheusSink::new(Role::Api.as_str(), &host).context("metrics setup failed")?,
    )]);
    let app = api::router(AppState::with_metrics(
        config.clone(),
        pool.clone(),
        Role::Api,
        auth,
        metrics,
    ));

    let listener = TcpListener::bind(bind)
        .await
        .with_context(|| format!("cannot bind {bind}"))?;
    tracing::info!(%bind, "notifier-api listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown::signal())
        .await
        .context("http server failed")?;

    pool.close().await;
    tracing::info!("notifier-api stopped");
    Ok(())
}
