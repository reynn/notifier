//! Worker-core integration tests.
//!
//! Requires `NOTIFIER_TEST_DATABASE_URL`; skips otherwise. The file serializes
//! its tests because the claim query is intentionally global, not app-scoped.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use chrono::Utc;
use notifier::{
    MIGRATOR,
    config::Config,
    domain::{Channel, Delivery, DeliveryStatus},
    providers::{
        ChannelDriver, DriverError, DriverRegistry, Receipt, RenderedMessage, ResolvedTarget,
    },
    queue::Worker,
    store::postgres::{self, DeliveryOutcome, NewDelivery, NewNotification},
    templates::NewTemplate,
};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

const WORKER: &str = "test-worker";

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

fn config(suffix: &str, app: &str) -> Config {
    let raw = format!(
        r#"
[server]
bind = "127.0.0.1:0"

[[endpoints]]
id = "ops-{suffix}"
app_id = "{app}"
channel = "discord"
webhook_url_env = "DISCORD_URL"
"#
    );
    let config: Config = toml::from_str(&raw).expect("test config parses");
    config.validate().expect("test config validates");
    config
}

fn suffix() -> String {
    Uuid::now_v7().simple().to_string()[..8].to_string()
}

async fn seed_template(pool: &PgPool, app: &str, name: &str, body: &str) -> i32 {
    let new = NewTemplate {
        name: name.to_string(),
        subject: None,
        default_body: body.to_string(),
        channel_bodies: BTreeMap::new(),
        activate: true,
    };
    postgres::create_template_version(pool, app, &new)
        .await
        .expect("seed template")
        .version
}

fn new_delivery(endpoint: &str) -> NewDelivery {
    NewDelivery {
        id: Uuid::now_v7(),
        routing_rule_id: None,
        channel: Channel::Discord,
        endpoint_id: endpoint.to_string(),
        recipient: None,
    }
}

async fn seed_notification(
    pool: &PgPool,
    app: &str,
    name: &str,
    version: i32,
    data: Value,
    deliveries: Vec<NewDelivery>,
) -> Uuid {
    let notification_id = Uuid::now_v7();
    let notification = NewNotification {
        id: notification_id,
        app_id: app.to_string(),
        idempotency_key: None,
        request_hash: "test".to_string(),
        event: name.to_string(),
        template_name: name.to_string(),
        template_version: version,
        recipient: None,
        data,
    };
    postgres::insert_notification_with_deliveries(pool, &notification, &deliveries)
        .await
        .expect("seed notification");
    notification_id
}

async fn seed_single(pool: &PgPool, app: &str, suffix: &str, body: &str, data: Value) -> Delivery {
    let name = "build_failed";
    let version = seed_template(pool, app, name, body).await;
    let delivery = new_delivery(&format!("ops-{suffix}"));
    let id = delivery.id;
    seed_notification(pool, app, name, version, data, vec![delivery]).await;
    postgres::get_delivery(pool, app, id)
        .await
        .expect("read delivery")
        .expect("delivery exists")
}

async fn mark_claimed(pool: &PgPool, id: Uuid) {
    let affected = sqlx::query(
        "UPDATE deliveries
         SET status = 'sending', locked_by = $2, locked_at = now(),
             lease_expires_at = now() + interval '5 minutes', updated_at = now()
         WHERE id = $1",
    )
    .bind(id)
    .bind(WORKER)
    .execute(pool)
    .await
    .expect("mark claimed")
    .rows_affected();
    assert_eq!(affected, 1);
}

/// The claim query is global, not app-scoped. Make this test's rows the oldest
/// due so a claim batch deterministically includes them even if another test
/// binary left queued work behind.
async fn make_due_first(pool: &PgPool, notification_id: Uuid) {
    sqlx::query(
        "UPDATE deliveries SET next_attempt_at = '2000-01-01T00:00:00Z'::timestamptz
         WHERE notification_id = $1",
    )
    .bind(notification_id)
    .execute(pool)
    .await
    .expect("make deliveries due first");
}

async fn cleanup_app(pool: &PgPool, app: &str) {
    sqlx::query("DELETE FROM notifications WHERE app_id = $1")
        .bind(app)
        .execute(pool)
        .await
        .expect("delete notifications");
    sqlx::query("DELETE FROM templates WHERE app_id = $1")
        .bind(app)
        .execute(pool)
        .await
        .expect("delete templates");
}

#[derive(Debug, Clone, Copy)]
enum FakeResult {
    Delivered,
    Retryable,
    Permanent,
}

struct FakeDriver {
    result: FakeResult,
    calls: AtomicUsize,
}

impl FakeDriver {
    fn new(result: FakeResult) -> Arc<Self> {
        Arc::new(Self {
            result,
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ChannelDriver for FakeDriver {
    fn channel(&self) -> Channel {
        Channel::Discord
    }

    async fn send(
        &self,
        _message: &RenderedMessage,
        _target: &ResolvedTarget,
    ) -> Result<Receipt, DriverError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self.result {
            FakeResult::Delivered => Ok(Receipt {
                provider_ref: Some("fake-ref".to_string()),
            }),
            FakeResult::Retryable => {
                Err(DriverError::retryable("http_503", "upstream unavailable"))
            }
            FakeResult::Permanent => Err(DriverError::permanent("http_400", "bad request")),
        }
    }
}

fn worker(pool: &PgPool, config: Config, driver: Arc<FakeDriver>) -> Worker {
    let driver: Arc<dyn ChannelDriver> = driver;
    Worker::new(
        Arc::new(config),
        pool.clone(),
        WORKER,
        DriverRegistry::new(vec![driver]),
    )
}

/// Always fails an SMS permanently. Used to prove the worker does not invent a
/// fallback delivery when the only channel dead-letters.
struct FakeSmsDriver;

#[async_trait]
impl ChannelDriver for FakeSmsDriver {
    fn channel(&self) -> Channel {
        Channel::Sms
    }

    async fn send(
        &self,
        _message: &RenderedMessage,
        _target: &ResolvedTarget,
    ) -> Result<Receipt, DriverError> {
        Err(DriverError::permanent("http_400", "invalid To number"))
    }
}

async fn reload(pool: &PgPool, app: &str, id: Uuid) -> Delivery {
    postgres::get_delivery(pool, app, id)
        .await
        .expect("read delivery")
        .expect("delivery exists")
}

#[derive(sqlx::FromRow)]
struct AttemptRow {
    attempt_no: i32,
    outcome: String,
    provider_ref: Option<String>,
    error_code: Option<String>,
    error_message: Option<String>,
}

async fn attempts(pool: &PgPool, delivery_id: Uuid) -> Vec<AttemptRow> {
    sqlx::query_as::<_, AttemptRow>(
        "SELECT attempt_no, outcome, provider_ref, error_code, error_message
         FROM delivery_attempts
         WHERE delivery_id = $1
         ORDER BY attempt_no",
    )
    .bind(delivery_id)
    .fetch_all(pool)
    .await
    .expect("read attempts")
}

#[tokio::test]
async fn two_workers_claim_disjoint_rows() {
    if database_url().is_none() {
        eprintln!(
            "skipping two_workers_claim_disjoint_rows: NOTIFIER_TEST_DATABASE_URL is not set"
        );
        return;
    }
    let _guard = DB_LOCK.lock().await;
    let pool = pool().await;
    let suffix = suffix();
    let app = format!("claim-{suffix}");

    let version = seed_template(&pool, &app, "build_failed", "Build failed").await;
    let deliveries: Vec<NewDelivery> = (0..4)
        .map(|_| new_delivery(&format!("ops-{suffix}")))
        .collect();
    let expected: Vec<Uuid> = deliveries.iter().map(|delivery| delivery.id).collect();
    let notification_id =
        seed_notification(&pool, &app, "build_failed", version, json!({}), deliveries).await;
    make_due_first(&pool, notification_id).await;

    let (first, second) = tokio::join!(
        postgres::claim_deliveries(&pool, "worker-a", 2, 300, &[Channel::Discord]),
        postgres::claim_deliveries(&pool, "worker-b", 2, 300, &[Channel::Discord]),
    );
    let first = first.expect("worker a claim");
    let second = second.expect("worker b claim");

    let mut claimed: Vec<Uuid> = first
        .iter()
        .chain(second.iter())
        .map(|delivery| delivery.id)
        .filter(|id| expected.contains(id))
        .collect();
    claimed.sort_unstable();
    claimed.dedup();
    assert_eq!(claimed.len(), 4, "each row must be claimed exactly once");
    assert_eq!(first.len() + second.len(), 4);
    assert!(
        first
            .iter()
            .all(|delivery| delivery.status == DeliveryStatus::Sending)
    );
    assert!(
        second
            .iter()
            .all(|delivery| delivery.status == DeliveryStatus::Sending)
    );

    let locked_a: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deliveries WHERE app_id = $1 AND locked_by = 'worker-a'",
    )
    .bind(&app)
    .fetch_one(&pool)
    .await
    .unwrap();
    let locked_b: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deliveries WHERE app_id = $1 AND locked_by = 'worker-b'",
    )
    .bind(&app)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(locked_a, 2);
    assert_eq!(locked_b, 2);

    let third = postgres::claim_deliveries(&pool, "worker-c", 10, 300, &[Channel::Discord])
        .await
        .expect("third claim");
    assert!(
        third
            .iter()
            .all(|delivery| !expected.contains(&delivery.id)),
        "active leases must not be reclaimed"
    );

    cleanup_app(&pool, &app).await;
    pool.close().await;
}

#[tokio::test]
async fn claim_is_restricted_to_driver_channels() {
    if database_url().is_none() {
        eprintln!(
            "skipping claim_is_restricted_to_driver_channels: NOTIFIER_TEST_DATABASE_URL is not set"
        );
        return;
    }
    let _guard = DB_LOCK.lock().await;
    let pool = pool().await;
    let suffix = suffix();
    let app = format!("channels-{suffix}");

    let version = seed_template(&pool, &app, "build_failed", "Build failed").await;
    let discord = new_delivery(&format!("ops-{suffix}"));
    let webhook = NewDelivery {
        id: Uuid::now_v7(),
        routing_rule_id: None,
        channel: Channel::Webhook,
        endpoint_id: format!("hook-{suffix}"),
        recipient: None,
    };
    let webhook_id = webhook.id;
    let notification_id = seed_notification(
        &pool,
        &app,
        "build_failed",
        version,
        json!({}),
        vec![discord.clone(), webhook],
    )
    .await;
    make_due_first(&pool, notification_id).await;

    let discord_rows = postgres::claim_deliveries(&pool, "worker-d", 10, 300, &[Channel::Discord])
        .await
        .expect("discord claim");
    let ours: Vec<&Delivery> = discord_rows
        .iter()
        .filter(|delivery| delivery.notification_id == notification_id)
        .collect();
    assert_eq!(ours.len(), 1);
    assert_eq!(ours[0].channel, Channel::Discord);

    let still_queued = reload(&pool, &app, webhook_id).await;
    assert_eq!(
        still_queued.status,
        DeliveryStatus::Queued,
        "a webhook row must not be claimed by a Discord-only worker"
    );

    let webhook_rows = postgres::claim_deliveries(&pool, "worker-w", 10, 300, &[Channel::Webhook])
        .await
        .expect("webhook claim");
    assert!(
        webhook_rows
            .iter()
            .any(|delivery| delivery.id == webhook_id),
        "the webhook worker claims its own channel"
    );

    cleanup_app(&pool, &app).await;
    pool.close().await;
}

#[tokio::test]
async fn lease_reclaim_and_stale_owner_is_rejected() {
    if database_url().is_none() {
        eprintln!(
            "skipping lease_reclaim_and_stale_owner_is_rejected: NOTIFIER_TEST_DATABASE_URL is not set"
        );
        return;
    }
    let _guard = DB_LOCK.lock().await;
    let pool = pool().await;
    let suffix = suffix();
    let app = format!("lease-{suffix}");

    let delivery = seed_single(
        &pool,
        &app,
        &suffix,
        "Build {{ data.repo }} failed",
        json!({"repo": "notifier"}),
    )
    .await;

    let claimed = postgres::claim_deliveries(&pool, "worker-a", 10, 300, &[Channel::Discord])
        .await
        .expect("worker a claim");
    assert!(claimed.iter().any(|row| row.id == delivery.id));

    sqlx::query(
        "UPDATE deliveries SET lease_expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(delivery.id)
    .execute(&pool)
    .await
    .unwrap();

    let reclaimed = postgres::claim_deliveries(&pool, "worker-b", 10, 300, &[Channel::Discord])
        .await
        .expect("worker b claim");
    assert!(
        reclaimed.iter().any(|row| row.id == delivery.id),
        "expired lease must be reclaimable"
    );

    let stale = postgres::record_delivery_outcome(
        &pool,
        delivery.id,
        "worker-a",
        Utc::now(),
        &DeliveryOutcome::Delivered {
            provider_ref: Some("stale".to_string()),
        },
    )
    .await
    .expect("stale outcome");
    assert!(!stale, "worker a lost the lease and must not write");

    let fresh = postgres::record_delivery_outcome(
        &pool,
        delivery.id,
        "worker-b",
        Utc::now(),
        &DeliveryOutcome::Delivered {
            provider_ref: Some("fresh".to_string()),
        },
    )
    .await
    .expect("fresh outcome");
    assert!(fresh);

    let after = reload(&pool, &app, delivery.id).await;
    assert_eq!(after.status, DeliveryStatus::Delivered);
    assert_eq!(after.attempt_count, 1);
    let attempts = attempts(&pool, delivery.id).await;
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].provider_ref.as_deref(), Some("fresh"));

    cleanup_app(&pool, &app).await;
    pool.close().await;
}

#[tokio::test]
async fn success_records_attempt_and_delivers() {
    if database_url().is_none() {
        eprintln!(
            "skipping success_records_attempt_and_delivers: NOTIFIER_TEST_DATABASE_URL is not set"
        );
        return;
    }
    let _guard = DB_LOCK.lock().await;
    let pool = pool().await;
    let suffix = suffix();
    let app = format!("ok-{suffix}");

    let delivery = seed_single(
        &pool,
        &app,
        &suffix,
        "Build {{ data.repo }} failed",
        json!({"repo": "notifier"}),
    )
    .await;
    mark_claimed(&pool, delivery.id).await;

    let driver = FakeDriver::new(FakeResult::Delivered);
    let worker = worker(&pool, config(&suffix, &app), driver.clone());
    worker
        .process_delivery(reload(&pool, &app, delivery.id).await)
        .await
        .expect("process delivery");

    assert_eq!(driver.calls(), 1);
    let after = reload(&pool, &app, delivery.id).await;
    assert_eq!(after.status, DeliveryStatus::Delivered);
    assert_eq!(after.attempt_count, 1);
    assert_eq!(after.last_error, None);

    let attempts = attempts(&pool, delivery.id).await;
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].attempt_no, 1);
    assert_eq!(attempts[0].outcome, "delivered");
    assert_eq!(attempts[0].provider_ref.as_deref(), Some("fake-ref"));
    assert_eq!(attempts[0].error_code, None);

    cleanup_app(&pool, &app).await;
    pool.close().await;
}

#[tokio::test]
async fn render_failure_dead_letters_without_calling_the_driver() {
    if database_url().is_none() {
        eprintln!(
            "skipping render_failure_dead_letters_without_calling_the_driver: NOTIFIER_TEST_DATABASE_URL is not set"
        );
        return;
    }
    let _guard = DB_LOCK.lock().await;
    let pool = pool().await;
    let suffix = suffix();
    let app = format!("render-{suffix}");

    let delivery = seed_single(
        &pool,
        &app,
        &suffix,
        "Build {{ data.repo }} failed",
        json!({}),
    )
    .await;
    mark_claimed(&pool, delivery.id).await;

    let driver = FakeDriver::new(FakeResult::Delivered);
    let worker = worker(&pool, config(&suffix, &app), driver.clone());
    worker
        .process_delivery(reload(&pool, &app, delivery.id).await)
        .await
        .expect("process delivery");

    assert_eq!(driver.calls(), 0, "render failures must not reach a driver");
    let after = reload(&pool, &app, delivery.id).await;
    assert_eq!(after.status, DeliveryStatus::Dead);
    assert_eq!(after.attempt_count, 1);
    let error = after.last_error.expect("last_error");
    assert!(error.contains("undefined value"), "{error}");

    let attempts = attempts(&pool, delivery.id).await;
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].outcome, "permanent");
    assert_eq!(attempts[0].error_code.as_deref(), Some("render_error"));
    assert!(
        attempts[0]
            .error_message
            .as_deref()
            .unwrap()
            .contains("undefined")
    );

    cleanup_app(&pool, &app).await;
    pool.close().await;
}

#[tokio::test]
async fn retryable_failure_requeues_with_backoff() {
    if database_url().is_none() {
        eprintln!(
            "skipping retryable_failure_requeues_with_backoff: NOTIFIER_TEST_DATABASE_URL is not set"
        );
        return;
    }
    let _guard = DB_LOCK.lock().await;
    let pool = pool().await;
    let suffix = suffix();
    let app = format!("retry-{suffix}");

    let delivery = seed_single(
        &pool,
        &app,
        &suffix,
        "Build {{ data.repo }} failed",
        json!({"repo": "notifier"}),
    )
    .await;
    mark_claimed(&pool, delivery.id).await;

    let driver = FakeDriver::new(FakeResult::Retryable);
    let worker = worker(&pool, config(&suffix, &app), driver.clone());
    worker
        .process_delivery(reload(&pool, &app, delivery.id).await)
        .await
        .expect("process delivery");

    let after = reload(&pool, &app, delivery.id).await;
    assert_eq!(after.status, DeliveryStatus::Queued);
    assert_eq!(after.attempt_count, 1);
    assert!(
        after.next_attempt_at > Utc::now() + chrono::Duration::seconds(20),
        "backoff must be at least the 30s schedule minus jitter: {}",
        after.next_attempt_at
    );
    assert!(
        after.next_attempt_at < Utc::now() + chrono::Duration::seconds(40),
        "backoff must stay within the 30s schedule plus jitter: {}",
        after.next_attempt_at
    );
    assert!(
        after
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("upstream unavailable")
    );

    let attempts = attempts(&pool, delivery.id).await;
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].outcome, "retryable");
    assert_eq!(attempts[0].error_code.as_deref(), Some("http_503"));

    cleanup_app(&pool, &app).await;
    pool.close().await;
}

#[tokio::test]
async fn permanent_failure_dead_letters_immediately() {
    if database_url().is_none() {
        eprintln!(
            "skipping permanent_failure_dead_letters_immediately: NOTIFIER_TEST_DATABASE_URL is not set"
        );
        return;
    }
    let _guard = DB_LOCK.lock().await;
    let pool = pool().await;
    let suffix = suffix();
    let app = format!("perm-{suffix}");

    let delivery = seed_single(
        &pool,
        &app,
        &suffix,
        "Build {{ data.repo }} failed",
        json!({"repo": "notifier"}),
    )
    .await;
    mark_claimed(&pool, delivery.id).await;

    let driver = FakeDriver::new(FakeResult::Permanent);
    let worker = worker(&pool, config(&suffix, &app), driver.clone());
    worker
        .process_delivery(reload(&pool, &app, delivery.id).await)
        .await
        .expect("process delivery");

    let after = reload(&pool, &app, delivery.id).await;
    assert_eq!(after.status, DeliveryStatus::Dead);
    assert_eq!(after.attempt_count, 1);
    assert_eq!(after.last_error.as_deref(), Some("bad request"));

    let attempts = attempts(&pool, delivery.id).await;
    assert_eq!(attempts[0].outcome, "permanent");
    assert_eq!(attempts[0].error_code.as_deref(), Some("http_400"));

    cleanup_app(&pool, &app).await;
    pool.close().await;
}

#[tokio::test]
async fn permanent_sms_failure_creates_no_fallback_delivery() {
    if database_url().is_none() {
        eprintln!(
            "skipping permanent_sms_failure_creates_no_fallback_delivery: NOTIFIER_TEST_DATABASE_URL is not set"
        );
        return;
    }
    let _guard = DB_LOCK.lock().await;
    let pool = pool().await;
    let suffix = suffix();
    let app = format!("sms-{suffix}");

    let endpoint_id = format!("sms-{suffix}");
    let raw = format!(
        r#"
[[endpoints]]
id = "{endpoint_id}"
app_id = "{app}"
channel = "sms"
from = "+15550000000"
account_sid_env = "TWILIO_SID"
auth_token_env = "TWILIO_TOKEN"
"#
    );
    let config: Config = toml::from_str(&raw).expect("sms test config parses");
    config.validate().expect("sms test config validates");

    let version = seed_template(&pool, &app, "build_failed", "Build failed").await;
    let delivery = NewDelivery {
        id: Uuid::now_v7(),
        routing_rule_id: None,
        channel: Channel::Sms,
        endpoint_id,
        recipient: Some("+15551234567".to_string()),
    };
    let delivery_id = delivery.id;
    let notification_id = seed_notification(
        &pool,
        &app,
        "build_failed",
        version,
        json!({}),
        vec![delivery],
    )
    .await;
    mark_claimed(&pool, delivery_id).await;

    let driver: Arc<dyn ChannelDriver> = Arc::new(FakeSmsDriver);
    let worker = Worker::new(
        Arc::new(config),
        pool.clone(),
        WORKER,
        DriverRegistry::new(vec![driver]),
    );
    worker
        .process_delivery(reload(&pool, &app, delivery_id).await)
        .await
        .expect("process delivery");

    let after = reload(&pool, &app, delivery_id).await;
    assert_eq!(after.status, DeliveryStatus::Dead);
    assert_eq!(after.attempt_count, 1);
    assert_eq!(after.last_error.as_deref(), Some("invalid To number"));

    let deliveries: i64 =
        sqlx::query_scalar("SELECT count(*) FROM deliveries WHERE notification_id = $1")
            .bind(notification_id)
            .fetch_one(&pool)
            .await
            .expect("count deliveries");
    assert_eq!(
        deliveries, 1,
        "a failed SMS must dead-letter without creating a fallback delivery"
    );

    cleanup_app(&pool, &app).await;
    pool.close().await;
}

#[tokio::test]
async fn exhausted_attempts_dead_letter() {
    if database_url().is_none() {
        eprintln!("skipping exhausted_attempts_dead_letter: NOTIFIER_TEST_DATABASE_URL is not set");
        return;
    }
    let _guard = DB_LOCK.lock().await;
    let pool = pool().await;
    let suffix = suffix();
    let app = format!("exhaust-{suffix}");

    let delivery = seed_single(
        &pool,
        &app,
        &suffix,
        "Build {{ data.repo }} failed",
        json!({"repo": "notifier"}),
    )
    .await;
    sqlx::query("UPDATE deliveries SET attempt_count = 5 WHERE id = $1")
        .bind(delivery.id)
        .execute(&pool)
        .await
        .unwrap();
    mark_claimed(&pool, delivery.id).await;

    let driver = FakeDriver::new(FakeResult::Retryable);
    let worker = worker(&pool, config(&suffix, &app), driver.clone());
    worker
        .process_delivery(reload(&pool, &app, delivery.id).await)
        .await
        .expect("process delivery");

    let after = reload(&pool, &app, delivery.id).await;
    assert_eq!(after.status, DeliveryStatus::Dead);
    assert_eq!(after.attempt_count, 6);
    assert!(
        after
            .last_error
            .as_deref()
            .unwrap_or_default()
            .starts_with("attempts exhausted")
    );

    let attempts = attempts(&pool, delivery.id).await;
    assert_eq!(attempts[0].attempt_no, 6);
    assert_eq!(attempts[0].outcome, "exhausted");

    cleanup_app(&pool, &app).await;
    pool.close().await;
}

#[tokio::test]
async fn run_loop_claims_processes_and_stops() {
    if database_url().is_none() {
        eprintln!(
            "skipping run_loop_claims_processes_and_stops: NOTIFIER_TEST_DATABASE_URL is not set"
        );
        return;
    }
    let _guard = DB_LOCK.lock().await;
    let pool = pool().await;
    let suffix = suffix();
    let app = format!("loop-{suffix}");

    let delivery = seed_single(
        &pool,
        &app,
        &suffix,
        "Build {{ data.repo }} failed",
        json!({"repo": "notifier"}),
    )
    .await;
    make_due_first(&pool, delivery.notification_id).await;

    let driver = FakeDriver::new(FakeResult::Delivered);
    let worker = Arc::new(worker(&pool, config(&suffix, &app), driver.clone()));
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let handle = tokio::spawn({
        let worker = worker.clone();
        async move { worker.run(shutdown_rx).await }
    });

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let current = reload(&pool, &app, delivery.id).await;
        if current.status == DeliveryStatus::Delivered {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "worker loop did not deliver before the deadline"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(driver.calls(), 1);

    shutdown_tx.send(true).expect("send shutdown");
    tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("worker loop stops promptly")
        .expect("worker task")
        .expect("worker loop");

    cleanup_app(&pool, &app).await;
    pool.close().await;
}

#[tokio::test]
async fn cleanup_removes_expired_notifications_and_children() {
    if database_url().is_none() {
        eprintln!(
            "skipping cleanup_removes_expired_notifications_and_children: NOTIFIER_TEST_DATABASE_URL is not set"
        );
        return;
    }
    let _guard = DB_LOCK.lock().await;
    let pool = pool().await;
    let suffix = suffix();
    let app = format!("cleanup-{suffix}");

    let delivery = seed_single(
        &pool,
        &app,
        &suffix,
        "Build {{ data.repo }} failed",
        json!({"repo": "notifier"}),
    )
    .await;
    mark_claimed(&pool, delivery.id).await;
    let driver = FakeDriver::new(FakeResult::Delivered);
    let worker = worker(&pool, config(&suffix, &app), driver.clone());
    worker
        .process_delivery(reload(&pool, &app, delivery.id).await)
        .await
        .expect("process delivery");
    assert_eq!(attempts(&pool, delivery.id).await.len(), 1);

    sqlx::query("UPDATE notifications SET created_at = now() - interval '40 days' WHERE id = $1")
        .bind(delivery.notification_id)
        .execute(&pool)
        .await
        .unwrap();

    let deleted = postgres::delete_expired_notifications(&pool, 30)
        .await
        .expect("cleanup");
    assert!(deleted >= 1);

    let notifications: i64 = sqlx::query_scalar("SELECT count(*) FROM notifications WHERE id = $1")
        .bind(delivery.notification_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let deliveries: i64 = sqlx::query_scalar("SELECT count(*) FROM deliveries WHERE id = $1")
        .bind(delivery.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let attempts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM delivery_attempts WHERE delivery_id = $1")
            .bind(delivery.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((notifications, deliveries, attempts), (0, 0, 0));

    cleanup_app(&pool, &app).await;
    pool.close().await;
}
