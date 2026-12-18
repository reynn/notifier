//! Worker claim loop, rendering, retry policy, and retention cleanup.
//!
//! Claim ownership is a row lease. The worker processes a claimed delivery
//! outside any transaction, then records the attempt and transition in a short
//! transaction guarded by `locked_by`. A crash between claim and outcome is
//! recovered by the lease, at the cost of at-least-once delivery.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Result;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::sync::watch;
use uuid::Uuid;

use crate::{
    config::{ChannelKind, Config},
    domain::{Channel, Delivery},
    metrics::{DeliveryResult, MetricsHub},
    providers::{DriverRegistry, RenderedMessage, ResolvedTarget},
    store::postgres::{self, DeliveryOutcome},
    templates::{CompiledTemplate, TemplateError},
};

const CLEANUP_INTERVAL: Duration = Duration::from_secs(3600);
const QUEUE_AGE_INTERVAL: Duration = Duration::from_secs(10);
const TEMPLATE_CACHE_TTL: Duration = Duration::from_secs(300);
const TEMPLATE_CACHE_MAX: usize = 1000;
const MAX_ERROR_LEN: usize = 2000;

/// Deterministic ±20% jitter derived from the delivery id and attempt number.
/// Determinism keeps tests stable while still spreading retries out in time.
pub fn backoff_delay(backoff_secs: &[u64], attempt_no: i32, delivery_id: Uuid) -> Duration {
    let index = ((attempt_no.max(1) - 1) as usize).min(backoff_secs.len().saturating_sub(1));
    let base = backoff_secs.get(index).copied().unwrap_or(30).max(1);

    let mut hasher = Sha256::new();
    hasher.update(delivery_id.as_bytes());
    hasher.update(attempt_no.to_be_bytes());
    let digest = hasher.finalize();
    let raw = u64::from_be_bytes(digest[..8].try_into().expect("eight byte digest prefix"));
    let factor = 0.8 + (raw % 401) as f64 / 1000.0;

    Duration::from_millis((base as f64 * 1000.0 * factor) as u64)
}

enum CachedTemplate {
    Found(Arc<CompiledTemplate>),
    Missing,
    Invalid(TemplateError),
}

type TemplateKey = (String, String, i32);
type CacheEntry = (Instant, Arc<CompiledTemplate>);

#[derive(Default)]
struct TemplateCache {
    entries: Mutex<HashMap<TemplateKey, CacheEntry>>,
}

impl TemplateCache {
    async fn get(
        &self,
        pool: &PgPool,
        app_id: &str,
        name: &str,
        version: i32,
    ) -> Result<CachedTemplate> {
        let key = (app_id.to_string(), name.to_string(), version);

        if let Some((at, compiled)) = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .cloned()
            && at.elapsed() < TEMPLATE_CACHE_TTL
        {
            return Ok(CachedTemplate::Found(compiled));
        }

        let Some(row) = postgres::get_template_version(pool, app_id, name, version).await? else {
            return Ok(CachedTemplate::Missing);
        };

        match CompiledTemplate::compile(&row) {
            Ok(compiled) => {
                let compiled = Arc::new(compiled);
                let mut entries = self
                    .entries
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if entries.len() >= TEMPLATE_CACHE_MAX {
                    entries.retain(|_, (at, _)| at.elapsed() < TEMPLATE_CACHE_TTL);
                }
                entries.insert(key, (Instant::now(), compiled.clone()));
                Ok(CachedTemplate::Found(compiled))
            }
            Err(err) => Ok(CachedTemplate::Invalid(err)),
        }
    }
}

/// Long-lived worker state. The loop is single-consumer per worker id; tests
/// drive [`Worker::process_delivery`] directly with a fake driver.
pub struct Worker {
    config: Arc<Config>,
    pool: PgPool,
    worker_id: String,
    drivers: DriverRegistry,
    templates: TemplateCache,
    metrics: MetricsHub,
}

impl Worker {
    pub fn new(
        config: Arc<Config>,
        pool: PgPool,
        worker_id: impl Into<String>,
        drivers: DriverRegistry,
    ) -> Self {
        Self::with_metrics(config, pool, worker_id, drivers, MetricsHub::noop())
    }

    pub fn with_metrics(
        config: Arc<Config>,
        pool: PgPool,
        worker_id: impl Into<String>,
        drivers: DriverRegistry,
        metrics: MetricsHub,
    ) -> Self {
        Self {
            config,
            pool,
            worker_id: worker_id.into(),
            drivers,
            templates: TemplateCache::default(),
            metrics,
        }
    }

    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    pub fn drivers_registered(&self) -> bool {
        !self.drivers.is_empty()
    }

    pub fn driver_channels(&self) -> Vec<Channel> {
        self.drivers.channels()
    }

    /// Polls for due deliveries until shutdown. An empty registry means this
    /// deployment cannot send anything, so the loop idles instead of claiming
    /// work it would only dead-letter.
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        if self.drivers.is_empty() {
            tracing::warn!(
                worker_id = %self.worker_id,
                "no channel drivers registered; claim loop is idle"
            );
        } else {
            tracing::info!(
                worker_id = %self.worker_id,
                channels = ?self.driver_channels(),
                batch_size = self.config.worker.batch_size,
                lease_secs = self.config.worker.lease_secs,
                "worker claim loop started"
            );
        }

        self.cleanup().await;
        self.update_queue_age().await;
        let mut last_cleanup = Instant::now();
        let mut last_queue_age = Instant::now();

        loop {
            if *shutdown.borrow() {
                break;
            }

            if last_cleanup.elapsed() >= CLEANUP_INTERVAL {
                self.cleanup().await;
                last_cleanup = Instant::now();
            }

            if last_queue_age.elapsed() >= QUEUE_AGE_INTERVAL {
                self.update_queue_age().await;
                last_queue_age = Instant::now();
            }

            if self.drivers.is_empty() {
                if sleep_or_shutdown(&mut shutdown, self.poll_interval()).await {
                    break;
                }
                continue;
            }

            let claimed = match postgres::claim_deliveries(
                &self.pool,
                &self.worker_id,
                self.config.worker.batch_size,
                self.config.worker.lease_secs,
                &self.drivers.channels(),
            )
            .await
            {
                Ok(rows) => rows,
                Err(err) => {
                    tracing::error!(error = %err, "claim query failed");
                    if sleep_or_shutdown(&mut shutdown, self.poll_interval()).await {
                        break;
                    }
                    continue;
                }
            };

            if claimed.is_empty() {
                if sleep_or_shutdown(&mut shutdown, self.poll_interval()).await {
                    break;
                }
                continue;
            }

            for delivery in claimed {
                if *shutdown.borrow() {
                    break;
                }
                let wait_ms = (Utc::now() - delivery.next_attempt_at)
                    .num_milliseconds()
                    .max(0) as u64;
                self.metrics
                    .claim_wait(delivery.channel, Duration::from_millis(wait_ms));
                if let Err(err) = self.process_delivery(delivery).await {
                    tracing::error!(
                        error = %err,
                        worker_id = %self.worker_id,
                        "delivery processing failed; lease will recover it"
                    );
                }
            }
        }

        tracing::info!(worker_id = %self.worker_id, "worker claim loop stopped");
        Ok(())
    }

    /// Renders, sends, and records one already-claimed delivery. The delivery
    /// must be `sending` and locked by this worker.
    pub async fn process_delivery(&self, delivery: Delivery) -> Result<()> {
        let started_at = Utc::now();

        let notification = match postgres::get_notification(
            &self.pool,
            &delivery.app_id,
            delivery.notification_id,
        )
        .await?
        {
            Some(notification) => notification,
            None => {
                return self
                    .dead(
                        &delivery,
                        started_at,
                        "notification_missing",
                        "notification row no longer exists",
                    )
                    .await;
            }
        };

        let template = match self
            .templates
            .get(
                &self.pool,
                &delivery.app_id,
                &notification.template_name,
                notification.template_version,
            )
            .await?
        {
            CachedTemplate::Found(template) => template,
            CachedTemplate::Missing => {
                return self
                    .dead(
                        &delivery,
                        started_at,
                        "template_missing",
                        format!(
                            "template '{}' version {} does not exist",
                            notification.template_name, notification.template_version
                        ),
                    )
                    .await;
            }
            CachedTemplate::Invalid(err) => {
                return self
                    .dead(&delivery, started_at, "template_invalid", err.to_string())
                    .await;
            }
        };

        let rendered = match template.render(delivery.channel, &notification.data) {
            Ok(rendered) => rendered,
            Err(err) => {
                return self
                    .dead(&delivery, started_at, "render_error", err.to_string())
                    .await;
            }
        };

        let endpoint = match self
            .config
            .endpoint(&delivery.app_id, &delivery.endpoint_id)
        {
            Some(endpoint) => endpoint.clone(),
            None => {
                return self
                    .dead(
                        &delivery,
                        started_at,
                        "endpoint_missing",
                        format!(
                            "endpoint '{}' is not configured for app '{}'",
                            delivery.endpoint_id, delivery.app_id
                        ),
                    )
                    .await;
            }
        };

        if channel_kind(endpoint.channel) != delivery.channel {
            return self
                .dead(
                    &delivery,
                    started_at,
                    "endpoint_channel_mismatch",
                    format!(
                        "endpoint '{}' is {} but the delivery channel is {}",
                        delivery.endpoint_id,
                        endpoint.channel.as_str(),
                        delivery.channel
                    ),
                )
                .await;
        }

        let Some(driver) = self.drivers.get(delivery.channel) else {
            return self
                .dead(
                    &delivery,
                    started_at,
                    "driver_unavailable",
                    format!("no driver registered for channel {}", delivery.channel),
                )
                .await;
        };

        let message = RenderedMessage {
            notification_id: notification.id,
            delivery_id: delivery.id,
            event: notification.event.clone(),
            template_name: notification.template_name.clone(),
            template_version: notification.template_version,
            data: notification.data.clone(),
            subject: rendered.subject,
            body: rendered.body,
        };
        let target = ResolvedTarget {
            app_id: delivery.app_id.clone(),
            endpoint_id: delivery.endpoint_id.clone(),
            channel: delivery.channel,
            recipient: delivery.recipient.clone(),
            endpoint,
        };

        let timeout = Duration::from_secs(self.config.worker.send_timeout_secs);
        let send_started = Instant::now();
        let outcome = match tokio::time::timeout(timeout, driver.send(&message, &target)).await {
            Err(_) => self.failure_outcome(
                &delivery,
                true,
                "timeout",
                format!("provider call timed out after {timeout:?}"),
                None,
            ),
            Ok(Ok(receipt)) => DeliveryOutcome::Delivered {
                provider_ref: receipt.provider_ref,
            },
            Ok(Err(err)) => self.failure_outcome(
                &delivery,
                err.retryable,
                err.code,
                truncate(&err.message),
                err.retry_after,
            ),
        };
        self.metrics
            .provider_latency(delivery.channel, send_started.elapsed());

        self.finish(&delivery, started_at, outcome).await
    }

    fn failure_outcome(
        &self,
        delivery: &Delivery,
        retryable: bool,
        code: &'static str,
        message: String,
        retry_after: Option<Duration>,
    ) -> DeliveryOutcome {
        let message = truncate(&message);
        let attempt_no = delivery.attempt_count + 1;

        if retryable && attempt_no < self.config.worker.max_attempts {
            let scheduled =
                backoff_delay(&self.config.worker.backoff_secs, attempt_no, delivery.id);
            // A provider-supplied Retry-After may extend the wait, never shorten it.
            let delay = retry_after
                .filter(|after| *after > scheduled)
                .unwrap_or(scheduled);
            let next_attempt_at = Utc::now()
                + chrono::Duration::from_std(delay).unwrap_or_else(|_| chrono::Duration::zero());
            DeliveryOutcome::Retry {
                next_attempt_at,
                error_code: Some(code.to_string()),
                error_message: message,
            }
        } else if retryable {
            DeliveryOutcome::Exhausted {
                error_code: Some(code.to_string()),
                error_message: format!("attempts exhausted: {message}"),
            }
        } else {
            DeliveryOutcome::Dead {
                error_code: Some(code.to_string()),
                error_message: message,
            }
        }
    }

    async fn dead(
        &self,
        delivery: &Delivery,
        started_at: DateTime<Utc>,
        code: &'static str,
        message: impl Into<String>,
    ) -> Result<()> {
        self.finish(
            delivery,
            started_at,
            DeliveryOutcome::Dead {
                error_code: Some(code.to_string()),
                error_message: truncate(&message.into()),
            },
        )
        .await
    }

    async fn finish(
        &self,
        delivery: &Delivery,
        started_at: DateTime<Utc>,
        outcome: DeliveryOutcome,
    ) -> Result<()> {
        let recorded = postgres::record_delivery_outcome(
            &self.pool,
            delivery.id,
            &self.worker_id,
            started_at,
            &outcome,
        )
        .await?;

        let (outcome_label, delivery_result, error_code) = match &outcome {
            DeliveryOutcome::Delivered { .. } => ("delivered", DeliveryResult::Delivered, None),
            DeliveryOutcome::Retry { error_code, .. } => {
                ("retryable", DeliveryResult::Retry, error_code.as_deref())
            }
            DeliveryOutcome::Dead { error_code, .. } => {
                ("permanent", DeliveryResult::Dead, error_code.as_deref())
            }
            DeliveryOutcome::Exhausted { error_code, .. } => (
                "exhausted",
                DeliveryResult::Exhausted,
                error_code.as_deref(),
            ),
        };

        // The provider call happened even if the lease was lost, so count the
        // attempt before deciding whether the row could be updated.
        self.metrics
            .delivery_outcome(delivery.channel, delivery_result);
        if delivery_result == DeliveryResult::Retry {
            self.metrics.retry_scheduled(delivery.channel);
        }

        if !recorded {
            tracing::warn!(
                delivery_id = %delivery.id,
                worker_id = %self.worker_id,
                "lease lost; outcome not recorded"
            );
            return Ok(());
        }

        tracing::info!(
            app_id = %delivery.app_id,
            notification_id = %delivery.notification_id,
            delivery_id = %delivery.id,
            channel = delivery.channel.as_str(),
            endpoint = %delivery.endpoint_id,
            routing_rule_id = ?delivery.routing_rule_id,
            attempt = delivery.attempt_count + 1,
            latency_ms = (Utc::now() - started_at).num_milliseconds(),
            outcome = outcome_label,
            error_code = ?error_code,
            "delivery attempt finished"
        );

        Ok(())
    }

    async fn cleanup(&self) {
        match postgres::delete_expired_notifications(&self.pool, self.config.worker.retention_days)
            .await
        {
            Ok(deleted) => {
                self.metrics.cleanup_deleted("notifications", deleted);
                tracing::info!(
                    deleted,
                    retention_days = self.config.worker.retention_days,
                    "retention cleanup complete"
                );
            }
            Err(err) => tracing::error!(error = %err, "retention cleanup failed"),
        }
    }

    /// Updates the oldest-due-age gauge without querying on every poll. The
    /// query is cheap and indexed, but ten seconds is enough for alerting.
    async fn update_queue_age(&self) {
        match postgres::oldest_queued_age_seconds(&self.pool).await {
            Ok(seconds) => self.metrics.queue_oldest_due_seconds(seconds),
            Err(err) => tracing::warn!(error = %err, "queue age query failed"),
        }
    }

    fn poll_interval(&self) -> Duration {
        Duration::from_millis(self.config.worker.poll_interval_ms)
    }
}

fn channel_kind(kind: ChannelKind) -> Channel {
    match kind {
        ChannelKind::Discord => Channel::Discord,
        ChannelKind::Email => Channel::Email,
        ChannelKind::Sms => Channel::Sms,
        ChannelKind::Webhook => Channel::Webhook,
    }
}

fn truncate(message: &str) -> String {
    if message.chars().count() <= MAX_ERROR_LEN {
        return message.to_string();
    }
    message.chars().take(MAX_ERROR_LEN).collect()
}

/// Sleeps unless shutdown flips first. Returns true when the worker should stop.
async fn sleep_or_shutdown(shutdown: &mut watch::Receiver<bool>, duration: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => false,
        changed = shutdown.changed() => changed.is_err() || *shutdown.borrow(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_uses_schedule_last_entry_and_jitter() {
        let delivery = Uuid::now_v7();
        let schedule = [30, 120];

        let first = backoff_delay(&schedule, 1, delivery).as_secs_f64();
        assert!((24.0..=36.0).contains(&first), "{first}");

        let second = backoff_delay(&schedule, 2, delivery).as_secs_f64();
        assert!((96.0..=144.0).contains(&second), "{second}");

        let past_end = backoff_delay(&schedule, 9, delivery).as_secs_f64();
        assert!((96.0..=144.0).contains(&past_end), "{past_end}");

        assert_eq!(
            backoff_delay(&schedule, 1, delivery),
            backoff_delay(&schedule, 1, delivery)
        );
        assert_ne!(
            backoff_delay(&schedule, 1, delivery),
            backoff_delay(&schedule, 2, delivery)
        );
    }

    #[test]
    fn channel_kind_maps_config_to_domain() {
        assert_eq!(channel_kind(ChannelKind::Discord), Channel::Discord);
        assert_eq!(channel_kind(ChannelKind::Email), Channel::Email);
        assert_eq!(channel_kind(ChannelKind::Sms), Channel::Sms);
        assert_eq!(channel_kind(ChannelKind::Webhook), Channel::Webhook);
    }

    #[test]
    fn truncate_bounds_error_messages() {
        assert_eq!(truncate("short"), "short");
        let long = "x".repeat(MAX_ERROR_LEN + 10);
        assert_eq!(truncate(&long).chars().count(), MAX_ERROR_LEN);
    }
}
