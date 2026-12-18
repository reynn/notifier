//! Metrics facade.
//!
//! Domain code emits events through [`MetricsHub`] and never imports a metrics
//! backend. A backend implements [`MetricsSink`]; the Prometheus sink is the
//! first one. Adding an OpenTelemetry, StatsD, or logging sink later means
//! implementing the trait and registering it in the hub, not editing call
//! sites.

pub mod prom;

use std::{sync::Arc, time::Duration};

use crate::domain::Channel;

/// Outcome of resolving an event against an app's routing rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteOutcome {
    Matched,
    NoRoute,
    InvalidActions,
}

impl RouteOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Matched => "matched",
            Self::NoRoute => "no_route",
            Self::InvalidActions => "invalid_actions",
        }
    }
}

/// Best-effort host identity for the `host` label. Deployments can set
/// `NOTIFIER_HOST`; otherwise the container hostname is used.
pub fn hostname() -> String {
    std::env::var("NOTIFIER_HOST")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("HOSTNAME")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| "unknown".to_string())
}

/// Terminal or intermediate result recorded for one delivery attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryResult {
    Delivered,
    Retry,
    Dead,
    Exhausted,
}

impl DeliveryResult {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::Retry => "retry",
            Self::Dead => "dead",
            Self::Exhausted => "exhausted",
        }
    }
}

/// A rendered metrics payload suitable for an HTTP scrape.
#[derive(Debug, Clone)]
pub struct Exposition {
    pub content_type: String,
    pub body: String,
}

/// A metrics backend. Every method has a no-op default, so a new backend only
/// implements the events it understands.
pub trait MetricsSink: Send + Sync {
    fn notification_accepted(&self, _app_id: &str) {}
    fn notification_replayed(&self, _app_id: &str) {}
    fn rate_limited(&self, _app_id: &str) {}
    fn route_resolution(&self, _outcome: RouteOutcome) {}
    fn delivery_outcome(&self, _channel: Channel, _outcome: DeliveryResult) {}
    fn retry_scheduled(&self, _channel: Channel) {}
    fn provider_latency(&self, _channel: Channel, _elapsed: Duration) {}
    fn claim_wait(&self, _channel: Channel, _elapsed: Duration) {}
    fn queue_oldest_due_seconds(&self, _seconds: f64) {}
    fn cleanup_deleted(&self, _relation: &str, _count: u64) {}

    /// Returns a scrapeable exposition when this backend supports pull-based
    /// collection. Push-only backends return `None`.
    fn render(&self) -> Option<Exposition> {
        None
    }
}

/// Fans one event out to every registered sink. Cloning shares the same sinks.
#[derive(Clone, Default)]
pub struct MetricsHub {
    sinks: Arc<Vec<Arc<dyn MetricsSink>>>,
}

impl MetricsHub {
    pub fn new(sinks: Vec<Arc<dyn MetricsSink>>) -> Self {
        Self {
            sinks: Arc::new(sinks),
        }
    }

    /// A hub with no backends. Every event is a no-op.
    pub fn noop() -> Self {
        Self::default()
    }

    pub fn is_enabled(&self) -> bool {
        !self.sinks.is_empty()
    }

    /// Returns the first backend that can serve a pull-based scrape. Only one
    /// HTTP exposition is mounted, so a second scrapeable backend should be
    /// added only if it replaces the first.
    pub fn render(&self) -> Option<Exposition> {
        self.sinks.iter().find_map(|sink| sink.render())
    }

    pub fn notification_accepted(&self, app_id: &str) {
        for sink in self.sinks.iter() {
            sink.notification_accepted(app_id);
        }
    }

    pub fn notification_replayed(&self, app_id: &str) {
        for sink in self.sinks.iter() {
            sink.notification_replayed(app_id);
        }
    }

    pub fn rate_limited(&self, app_id: &str) {
        for sink in self.sinks.iter() {
            sink.rate_limited(app_id);
        }
    }

    pub fn route_resolution(&self, outcome: RouteOutcome) {
        for sink in self.sinks.iter() {
            sink.route_resolution(outcome);
        }
    }

    pub fn delivery_outcome(&self, channel: Channel, outcome: DeliveryResult) {
        for sink in self.sinks.iter() {
            sink.delivery_outcome(channel, outcome);
        }
    }

    pub fn retry_scheduled(&self, channel: Channel) {
        for sink in self.sinks.iter() {
            sink.retry_scheduled(channel);
        }
    }

    pub fn provider_latency(&self, channel: Channel, elapsed: Duration) {
        for sink in self.sinks.iter() {
            sink.provider_latency(channel, elapsed);
        }
    }

    pub fn claim_wait(&self, channel: Channel, elapsed: Duration) {
        for sink in self.sinks.iter() {
            sink.claim_wait(channel, elapsed);
        }
    }

    pub fn queue_oldest_due_seconds(&self, seconds: f64) {
        for sink in self.sinks.iter() {
            sink.queue_oldest_due_seconds(seconds);
        }
    }

    pub fn cleanup_deleted(&self, relation: &str, count: u64) {
        for sink in self.sinks.iter() {
            sink.cleanup_deleted(relation, count);
        }
    }
}
