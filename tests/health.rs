//! Router wiring tests that do not require a live Postgres.
//!
//! The lazy pool fails on first use, which is exactly the degraded state
//! `/readyz` must report without panicking.

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use notifier::api::{self, AppState};
use notifier::auth::AuthRegistry;
use notifier::config::{Config, Role};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;

fn state(role: Role) -> AppState {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("config/notifier.toml");
    let config = Arc::new(Config::load_from_path(&path).expect("example config loads"));
    let options: PgConnectOptions = "postgres://notifier:notifier@127.0.0.1:1/notifier"
        .parse()
        .expect("valid url");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(1))
        .connect_lazy_with(options);
    AppState::new(config, pool, role, Arc::new(AuthRegistry::empty()))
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
