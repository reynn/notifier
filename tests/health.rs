//! Router wiring tests that do not require a live Postgres.
//!
//! The lazy pool fails on first use, which is exactly the degraded state
//! `/readyz` must report without panicking.

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header::CONTENT_TYPE};
use http_body_util::BodyExt;
use notifier::api::{self, AppState};
use notifier::auth::AuthRegistry;
use notifier::config::{Config, Role};
use notifier::domain::Channel;
use notifier::metrics::{DeliveryResult, MetricsHub, prom::PrometheusSink};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;

fn base() -> (Arc<Config>, sqlx::PgPool) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("config/notifier.toml");
    let config = Arc::new(Config::load_from_path(&path).expect("example config loads"));
    let options: PgConnectOptions = "postgres://notifier:notifier@127.0.0.1:1/notifier"
        .parse()
        .expect("valid url");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(1))
        .connect_lazy_with(options);
    (config, pool)
}

fn state(role: Role) -> AppState {
    let (config, pool) = base();
    AppState::new(config, pool, role, Arc::new(AuthRegistry::empty()))
}

fn metrics_state(role: Role, component: &str, host: &str) -> AppState {
    let (config, pool) = base();
    let sink = PrometheusSink::new(component, host).expect("metrics sink");
    let metrics = MetricsHub::new(vec![Arc::new(sink)]);
    AppState::with_metrics(config, pool, role, Arc::new(AuthRegistry::empty()), metrics)
}

async fn get(state: AppState, uri: &str) -> (StatusCode, serde_json::Value) {
    let response = api::router(state)
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

async fn get_raw(router: axum::Router, uri: &str) -> (StatusCode, Option<String>, String) {
    let response = router
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .expect("router responds");
    let status = response.status();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        content_type,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

#[tokio::test]
async fn healthz_is_liveness_only() {
    let (status, body) = get(state(Role::Api), "/healthz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
}

#[tokio::test]
async fn readyz_reports_database_failure_as_503() {
    let (status, body) = get(state(Role::Worker), "/readyz").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["status"], "not_ready");
    assert_eq!(body["role"], "worker");
    assert!(body["checks"]["database"].is_string());
    assert!(body["checks"]["schema"].is_string());
}

#[tokio::test]
async fn api_readiness_requires_admin_key_and_resolved_secrets() {
    let (status, body) = get(state(Role::Api), "/readyz").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let config = &body["checks"]["config"];
    assert!(config.is_array(), "expected a list of config problems");
}

#[tokio::test]
async fn api_metrics_are_prometheus_text_with_component_and_host() {
    let state = metrics_state(Role::Api, "api", "api-host-1");
    state.metrics.notification_accepted("default");
    state.metrics.rate_limited("default");
    state
        .metrics
        .route_resolution(notifier::metrics::RouteOutcome::Matched);

    let (status, content_type, body) = get_raw(api::router(state), "/metrics").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("text/plain; version=0.0.4"));
    assert!(body.contains("notifier_build_info"));
    assert!(body.contains("component=\"api\""));
    assert!(body.contains("host=\"api-host-1\""));
    assert!(body.contains("notifier_notifications_accepted_total"));
    assert!(body.contains("app_id=\"default\""));
}

#[tokio::test]
async fn worker_metrics_route_is_its_own_exposition() {
    let state = metrics_state(Role::Worker, "worker", "worker-host-1");
    state
        .metrics
        .delivery_outcome(Channel::Email, DeliveryResult::Delivered);
    state.metrics.retry_scheduled(Channel::Sms);

    let (status, content_type, body) = get_raw(api::health_router(state), "/metrics").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("text/plain; version=0.0.4"));
    assert!(body.contains("component=\"worker\""));
    assert!(body.contains("host=\"worker-host-1\""));
    assert!(body.contains("notifier_deliveries_total"));
    assert!(body.contains("channel=\"email\""));
    assert!(body.contains("outcome=\"delivered\""));
    assert!(body.contains("notifier_retries_total"));
    assert!(body.contains("channel=\"sms\""));
    assert!(!body.contains("component=\"api\""));
}
