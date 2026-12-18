//! HTTP surface for the API and worker health probes.
//!
//! The API mounts admin routes and the probes. The worker mounts only the
//! probes, so control-plane handlers are not reachable from that process.

pub mod admin;
pub mod extract;
pub mod notifications;

use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{StatusCode, header},
    response::IntoResponse,
    routing::{get, post, put},
};
use serde_json::{Map, json};
use sqlx::PgPool;
use tower_http::{
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    trace::TraceLayer,
};

use crate::{
    auth::AuthRegistry,
    config::{Config, Role},
    db,
    error::ApiError,
    metrics::MetricsHub,
    rate_limit::RateLimiter,
};

pub use extract::ApiJson;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub pool: PgPool,
    pub role: Role,
    pub auth: Arc<AuthRegistry>,
    pub limiter: Arc<RateLimiter>,
    pub metrics: MetricsHub,
}

impl AppState {
    pub fn new(config: Arc<Config>, pool: PgPool, role: Role, auth: Arc<AuthRegistry>) -> Self {
        Self::with_metrics(config, pool, role, auth, MetricsHub::noop())
    }

    pub fn with_metrics(
        config: Arc<Config>,
        pool: PgPool,
        role: Role,
        auth: Arc<AuthRegistry>,
        metrics: MetricsHub,
    ) -> Self {
        let limiter = Arc::new(RateLimiter::new(
            config.rate_limit.requests_per_minute,
            config.rate_limit.burst,
        ));
        Self {
            config,
            pool,
            role,
            auth,
            limiter,
            metrics,
        }
    }
}

/// API router: probes plus the admin surface.
pub fn router(state: AppState) -> Router {
    let limit = state.config.server.request_limit_kb.saturating_mul(1024);

    finish(
        stateful_routes()
            .merge(admin_routes())
            .with_state(state)
            .layer(DefaultBodyLimit::max(limit)),
    )
}

/// Worker router: probes only.
pub fn health_router(state: AppState) -> Router {
    finish(stateful_routes().with_state(state))
}

fn stateful_routes() -> Router<AppState> {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
}

fn admin_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/templates/{name}",
            put(admin::put_template).get(admin::get_template),
        )
        .route(
            "/v1/templates/{name}/versions/{version}",
            get(admin::get_template_version),
        )
        .route(
            "/v1/routing-rules/{event}",
            put(admin::put_rules).get(admin::get_rules),
        )
        .route("/v1/notifications", post(notifications::create))
        .route("/v1/notifications/{id}", get(notifications::get))
        .route(
            "/v1/deliveries/{id}/retry",
            post(notifications::retry_delivery),
        )
}

/// Path identifiers are part of URLs and of configuration references, so keep
/// them to a predictable ASCII set.
pub(crate) fn validate_identifier(value: &str, field: &str) -> Result<(), ApiError> {
    let valid = !value.is_empty()
        && value.len() <= 120
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'));

    if valid {
        Ok(())
    } else {
        Err(ApiError::unprocessable(
            "invalid_identifier",
            format!("{field} must be 1-120 characters of ASCII letters, digits, '_', '-', or '.'"),
        ))
    }
}

fn finish(router: Router) -> Router {
    router
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(TraceLayer::new_for_http())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
}

/// Liveness only: the process event loop is running.
async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

/// Prometheus scrape endpoint. The exposition already carries `component` and
/// `host` constant labels, so both processes can be scraped the same way.
async fn metrics(State(state): State<AppState>) -> impl IntoResponse {
    match state.metrics.render() {
        Some(exposition) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, exposition.content_type)],
            exposition.body,
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "metrics are not configured").into_response(),
    }
}

/// Readiness: database reachable, schema current, configuration resolvable.
async fn readyz(State(state): State<AppState>) -> impl IntoResponse {
    let mut checks = Map::new();
    let mut ready = true;

    let config_problems = state.config.readiness_problems(state.role);
    if config_problems.is_empty() {
        checks.insert("config".to_string(), json!("ok"));
    } else {
        ready = false;
        checks.insert("config".to_string(), json!(config_problems));
    }

    let ping = tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&state.pool),
    )
    .await;

    let database_ok = match ping {
        Ok(Ok(_)) => {
            checks.insert("database".to_string(), json!("ok"));
            true
        }
        Ok(Err(err)) => {
            ready = false;
            checks.insert(
                "database".to_string(),
                json!(format!("query failed: {err}")),
            );
            false
        }
        Err(_) => {
            ready = false;
            checks.insert("database".to_string(), json!("ping timed out"));
            false
        }
    };

    if database_ok {
        match tokio::time::timeout(Duration::from_secs(2), db::schema_status(&state.pool)).await {
            Ok(Ok(())) => {
                checks.insert("schema".to_string(), json!("current"));
            }
            Ok(Err(err)) => {
                ready = false;
                checks.insert("schema".to_string(), json!(err));
            }
            Err(_) => {
                ready = false;
                checks.insert("schema".to_string(), json!("schema check timed out"));
            }
        }
    } else {
        checks.insert("schema".to_string(), json!("skipped: database unavailable"));
    }

    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    (
        status,
        Json(json!({
            "status": if ready { "ready" } else { "not_ready" },
            "role": match state.role { Role::Api => "api", Role::Worker => "worker" },
            "checks": checks,
        })),
    )
}
