//! Delivery end-to-end tests: the real API router and a real worker against
//! Postgres, with a local HTTP sink standing in for a provider.
//!
//! Requires `NOTIFIER_TEST_DATABASE_URL`; skips otherwise. Tests are serialized
//! because the worker claim query is global per channel.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, Request, StatusCode, header},
    routing::post,
};
use hmac::{Hmac, Mac};
use http_body_util::BodyExt;
use notifier::{
    MIGRATOR,
    api::{self, AppState},
    auth::{AuthRegistry, KeySpec},
    config::{Config, Role, Scope},
    providers::{DriverRegistry, webhook::WebhookDriver},
    queue::Worker,
};
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::{PgPool, postgres::PgPoolOptions};
use tower::ServiceExt;
use uuid::Uuid;

const WORKER: &str = "delivery-flow-worker";

static DB_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn database_url() -> Option<String> {
    std::env::var("NOTIFIER_TEST_DATABASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
}

async fn pool() -> PgPool {
    let url = database_url().expect("checked by caller");
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .expect("connect to test database");
    MIGRATOR.run(&pool).await.expect("migrate test database");
    pool
}

fn suffix() -> String {
    Uuid::now_v7().simple().to_string()[..8].to_string()
}

fn config(app: &str, endpoint: &str, sink_url: &str, secret_env: &str) -> Config {
    let raw = format!(
        r#"
[rate_limit]
requests_per_minute = 100000
burst = 100000

[worker]
poll_interval_ms = 25
backoff_secs = [1]
send_timeout_secs = 5
lease_secs = 30

[[endpoints]]
id = "{endpoint}"
app_id = "{app}"
channel = "webhook"
url = "{sink_url}"
signing_secret_env = "{secret_env}"
"#
    );
    // Deliberately no validate(): the local sink is plain HTTP. The driver is
    // constructed permissively for the same reason.
    toml::from_str(&raw).expect("test config parses")
}

fn registry(token: &str, app: &str) -> AuthRegistry {
    AuthRegistry::from_specs(vec![KeySpec {
        token: token.to_string(),
        app_id: app.to_string(),
        name: "admin".to_string(),
        scopes: vec![Scope::Notify, Scope::Admin],
    }])
    .expect("registry")
}

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = request
        .body(body.map_or_else(axum::body::Body::empty, |value| {
            axum::body::Body::from(serde_json::to_vec(&value).expect("serialize body"))
        }))
        .expect("request builds");

    let response = app.clone().oneshot(request).await.expect("router responds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, headers, json)
}

#[derive(Debug, Clone)]
struct Captured {
    delivery_id: String,
    timestamp: String,
    signature: String,
    body: Vec<u8>,
}

#[derive(Clone)]
struct SinkState {
    captured: Arc<Mutex<Vec<Captured>>>,
    responses: Arc<Mutex<VecDeque<u16>>>,
}

async fn sink(State(state): State<SinkState>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let captured = Captured {
        delivery_id: header_value(&headers, "x-notifier-delivery-id"),
        timestamp: header_value(&headers, "x-notifier-timestamp"),
        signature: header_value(&headers, "x-notifier-signature"),
        body: body.to_vec(),
    };
    state.captured.lock().unwrap().push(captured);

    let status = state.responses.lock().unwrap().pop_front().unwrap_or(204);
    StatusCode::from_u16(status).expect("valid sink status")
}

fn header_value(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

struct Sink {
    url: String,
    state: SinkState,
}

async fn start_sink(responses: Vec<u16>) -> Sink {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind sink");
    let addr = listener.local_addr().expect("sink addr");
    let state = SinkState {
        captured: Arc::new(Mutex::new(Vec::new())),
        responses: Arc::new(Mutex::new(responses.into())),
    };
    let router = Router::new()
        .route("/hook", post(sink))
        .with_state(state.clone());
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, router).await {
            eprintln!("sink stopped: {err}");
        }
    });
    Sink {
        url: format!("http://{addr}/hook"),
        state,
    }
}

impl Sink {
    fn captured(&self) -> Vec<Captured> {
        self.state
            .captured
            .lock()
            .map(|captured| captured.clone())
            .unwrap_or_default()
    }
}

fn expected_signature(secret: &str, timestamp: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key");
    let mut message = Vec::new();
    message.extend_from_slice(timestamp.as_bytes());
    message.push(b'.');
    message.extend_from_slice(body);
    mac.update(&message);
    hex::encode(mac.finalize().into_bytes())
}

fn set_secret(name: &str, value: &str) {
    // SAFETY: this binary's tests are serialized by DB_LOCK and each uses a
    // unique variable name.
    unsafe { std::env::set_var(name, value) };
}

async fn seed_content(app: &Router, token: &str, event: &str, endpoint: &str) {
    let (status, _, body) = send(
        app,
        Method::PUT,
        &format!("/v1/templates/{event}"),
        Some(token),
        Some(json!({
            "default_body": "Build {{ data.repo }} failed",
            "channel_bodies": { "webhook": "Build {{ data.repo }} failed. {{ data.run_url }}" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, _, body) = send(
        app,
        Method::PUT,
        &format!("/v1/routing-rules/{event}"),
        Some(token),
        Some(json!({
            "rules": [{
                "priority": 10,
                "match": {},
                "actions": [{ "channel": "webhook", "endpoint": endpoint }]
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn post_notification(app: &Router, token: &str, event: &str) -> (String, String) {
    let (status, _, body) = send(
        app,
        Method::POST,
        "/v1/notifications",
        Some(token),
        Some(json!({
            "event": event,
            "data": { "repo": "notifier", "run_url": "https://ci.example.com/runs/42" },
            "recipient": { "id": "oncall-primary" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let notification_id = body["id"].as_str().expect("notification id").to_string();
    let delivery_id = body["deliveries"][0]["id"]
        .as_str()
        .expect("delivery id")
        .to_string();
    (notification_id, delivery_id)
}

async fn start_worker(
    pool: &PgPool,
    config: Config,
) -> (
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let worker = Arc::new(Worker::new(
        Arc::new(config),
        pool.clone(),
        WORKER,
        DriverRegistry::new(vec![Arc::new(WebhookDriver::allowing_private_addresses())]),
    ));
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let handle = tokio::spawn(async move { worker.run(shutdown_rx).await });
    (shutdown_tx, handle)
}

async fn stop_worker(
    shutdown: tokio::sync::watch::Sender<bool>,
    handle: tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let _ = shutdown.send(true);
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("worker stops")
        .expect("worker task")
        .expect("worker loop");
}

async fn wait_for_status(
    app: &Router,
    token: &str,
    notification_id: &str,
    wanted: &[&str],
) -> Value {
    let uri = format!("/v1/notifications/{notification_id}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let (status, _, body) = send(app, Method::GET, &uri, Some(token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if let Some(state) = body["status"].as_str()
            && wanted.contains(&state)
        {
            return body;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "notification did not reach {wanted:?}; last state {body}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[derive(sqlx::FromRow)]
struct AttemptRow {
    attempt_no: i32,
    outcome: String,
    error_code: Option<String>,
}

async fn attempts(pool: &PgPool, delivery_id: &str) -> Vec<AttemptRow> {
    sqlx::query_as::<_, AttemptRow>(
        "SELECT attempt_no, outcome, error_code
         FROM delivery_attempts
         WHERE delivery_id = $1
         ORDER BY attempt_no",
    )
    .bind(Uuid::parse_str(delivery_id).expect("delivery uuid"))
    .fetch_all(pool)
    .await
    .expect("read attempts")
}

async fn cleanup_app(pool: &PgPool, app: &str) {
    // Deliveries reference routing rules, so notifications go first (cascading
    // deliveries and attempts).
    sqlx::query("DELETE FROM notifications WHERE app_id = $1")
        .bind(app)
        .execute(pool)
        .await
        .expect("delete notifications");
    sqlx::query("DELETE FROM routing_rules WHERE app_id = $1")
        .bind(app)
        .execute(pool)
        .await
        .expect("delete routing rules");
    sqlx::query("DELETE FROM templates WHERE app_id = $1")
        .bind(app)
        .execute(pool)
        .await
        .expect("delete templates");
}

#[tokio::test]
async fn webhook_delivery_is_signed_and_recorded() {
    if database_url().is_none() {
        eprintln!(
            "skipping webhook_delivery_is_signed_and_recorded: NOTIFIER_TEST_DATABASE_URL is not set"
        );
        return;
    }
    let _guard = DB_LOCK.lock().await;
    let pool = pool().await;
    let suffix = suffix();
    let app_id = format!("flow-ok-{suffix}");
    let event = format!("build_failed_{suffix}");
    let endpoint = format!("hook-{suffix}");
    let token = format!("token-{suffix}");
    let secret_env = format!("HOOK_SECRET_OK_{suffix}");
    let secret = "super-secret-value";

    let sink = start_sink(vec![]).await;
    set_secret(&secret_env, secret);

    let config = config(&app_id, &endpoint, &sink.url, &secret_env);
    let state = AppState::new(
        Arc::new(config.clone()),
        pool.clone(),
        Role::Api,
        Arc::new(registry(&token, &app_id)),
    );
    let router = api::router(state);

    seed_content(&router, &token, &event, &endpoint).await;
    let (notification_id, delivery_id) = post_notification(&router, &token, &event).await;

    let (shutdown, worker) = start_worker(&pool, config).await;
    let body = wait_for_status(&router, &token, &notification_id, &["delivered"]).await;
    stop_worker(shutdown, worker).await;
    assert_eq!(body["deliveries"][0]["status"], "delivered");

    let captured = sink.captured();
    assert_eq!(captured.len(), 1, "sink should receive exactly one call");
    let call = &captured[0];
    assert_eq!(call.delivery_id, delivery_id);
    assert!(!call.timestamp.is_empty(), "timestamp header");
    let timestamp: i64 = call.timestamp.parse().expect("timestamp is seconds");
    let now = chrono::Utc::now().timestamp();
    assert!(
        (now - timestamp).abs() <= 300,
        "timestamp must be recent: {timestamp} vs {now}"
    );

    let expected = format!(
        "v1={}",
        expected_signature(secret, &call.timestamp, &call.body)
    );
    assert_eq!(call.signature, expected, "HMAC over timestamp.body");

    let payload: Value = serde_json::from_slice(&call.body).expect("json payload");
    assert_eq!(payload["event"], "notification");
    assert_eq!(payload["delivery_id"], delivery_id);
    assert_eq!(payload["notification_id"], notification_id);
    assert_eq!(payload["event_name"], event);
    assert_eq!(payload["template"]["name"], event);
    assert_eq!(payload["template"]["version"], 1);
    assert_eq!(payload["data"]["repo"], "notifier");
    assert!(
        payload["text"]
            .as_str()
            .unwrap()
            .contains("Build notifier failed."),
        "{payload}"
    );

    let attempts = attempts(&pool, &delivery_id).await;
    assert_eq!(attempts.len(), 1, "exactly one attempt row");
    assert_eq!(attempts[0].attempt_no, 1);
    assert_eq!(attempts[0].outcome, "delivered");
    assert_eq!(attempts[0].error_code, None);

    let row: (String, i32, Option<String>) =
        sqlx::query_as("SELECT status, attempt_count, last_error FROM deliveries WHERE id = $1")
            .bind(Uuid::parse_str(&delivery_id).unwrap())
            .fetch_one(&pool)
            .await
            .expect("read delivery");
    assert_eq!(row, ("delivered".to_string(), 1, None));

    cleanup_app(&pool, &app_id).await;
    pool.close().await;
}

#[tokio::test]
async fn upstream_503_retries_then_delivers() {
    if database_url().is_none() {
        eprintln!(
            "skipping upstream_503_retries_then_delivers: NOTIFIER_TEST_DATABASE_URL is not set"
        );
        return;
    }
    let _guard = DB_LOCK.lock().await;
    let pool = pool().await;
    let suffix = suffix();
    let app_id = format!("flow-retry-{suffix}");
    let event = format!("build_failed_{suffix}");
    let endpoint = format!("hook-{suffix}");
    let token = format!("token-{suffix}");
    let secret_env = format!("HOOK_SECRET_RETRY_{suffix}");

    let sink = start_sink(vec![503, 503, 204]).await;
    set_secret(&secret_env, "retry-secret");

    let config = config(&app_id, &endpoint, &sink.url, &secret_env);
    let state = AppState::new(
        Arc::new(config.clone()),
        pool.clone(),
        Role::Api,
        Arc::new(registry(&token, &app_id)),
    );
    let router = api::router(state);

    seed_content(&router, &token, &event, &endpoint).await;
    let (notification_id, delivery_id) = post_notification(&router, &token, &event).await;

    let (shutdown, worker) = start_worker(&pool, config).await;
    let body = wait_for_status(&router, &token, &notification_id, &["delivered"]).await;
    stop_worker(shutdown, worker).await;
    assert_eq!(body["deliveries"][0]["status"], "delivered");

    let attempts = attempts(&pool, &delivery_id).await;
    let outcomes: Vec<&str> = attempts.iter().map(|row| row.outcome.as_str()).collect();
    assert_eq!(
        outcomes,
        ["retryable", "retryable", "delivered"],
        "three attempts"
    );
    assert_eq!(attempts[0].error_code.as_deref(), Some("http_503"));
    assert_eq!(sink.captured().len(), 3);

    cleanup_app(&pool, &app_id).await;
    pool.close().await;
}

#[tokio::test]
async fn upstream_400_dead_letters_without_retrying() {
    if database_url().is_none() {
        eprintln!(
            "skipping upstream_400_dead_letters_without_retrying: NOTIFIER_TEST_DATABASE_URL is not set"
        );
        return;
    }
    let _guard = DB_LOCK.lock().await;
    let pool = pool().await;
    let suffix = suffix();
    let app_id = format!("flow-perm-{suffix}");
    let event = format!("build_failed_{suffix}");
    let endpoint = format!("hook-{suffix}");
    let token = format!("token-{suffix}");
    let secret_env = format!("HOOK_SECRET_PERM_{suffix}");

    let sink = start_sink(vec![400]).await;
    set_secret(&secret_env, "perm-secret");

    let config = config(&app_id, &endpoint, &sink.url, &secret_env);
    let state = AppState::new(
        Arc::new(config.clone()),
        pool.clone(),
        Role::Api,
        Arc::new(registry(&token, &app_id)),
    );
    let router = api::router(state);

    seed_content(&router, &token, &event, &endpoint).await;
    let (notification_id, delivery_id) = post_notification(&router, &token, &event).await;

    let (shutdown, worker) = start_worker(&pool, config).await;
    let body = wait_for_status(&router, &token, &notification_id, &["failed"]).await;
    stop_worker(shutdown, worker).await;
    assert_eq!(body["deliveries"][0]["status"], "dead");

    let attempts = attempts(&pool, &delivery_id).await;
    assert_eq!(attempts.len(), 1, "permanent failures consume one attempt");
    assert_eq!(attempts[0].outcome, "permanent");
    assert_eq!(attempts[0].error_code.as_deref(), Some("http_400"));
    assert_eq!(sink.captured().len(), 1);

    let row: (String, i32) =
        sqlx::query_as("SELECT status, attempt_count FROM deliveries WHERE id = $1")
            .bind(Uuid::parse_str(&delivery_id).unwrap())
            .fetch_one(&pool)
            .await
            .expect("read delivery");
    assert_eq!(row, ("dead".to_string(), 1));

    cleanup_app(&pool, &app_id).await;
    pool.close().await;
}
