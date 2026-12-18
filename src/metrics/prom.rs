//! Prometheus exposition for the metrics facade.
//!
//! Every metric carries constant `component` and `host` labels so a scrape can
//! distinguish an API process from a worker process, and one replica from
//! another, even when several targets are aggregated together.

use std::time::Duration;

use prometheus::{
    Encoder, Gauge, HistogramOpts, HistogramVec, IntCounterVec, IntGauge, Opts, Registry,
    TextEncoder,
};

use super::{DeliveryResult, Exposition, MetricsSink, RouteOutcome};
use crate::domain::Channel;

const LATENCY_BUCKETS: &[f64] = &[0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0];
const WAIT_BUCKETS: &[f64] = &[
    0.01, 0.1, 0.5, 1.0, 5.0, 15.0, 30.0, 60.0, 300.0, 900.0, 3600.0,
];

/// Prometheus-backed metrics sink. Construction registers every series in a
/// private registry; the process exposes it at `GET /metrics`.
pub struct PrometheusSink {
    registry: Registry,
    notifications_accepted: IntCounterVec,
    notifications_replayed: IntCounterVec,
    rate_limited: IntCounterVec,
    route_resolutions: IntCounterVec,
    deliveries: IntCounterVec,
    retries: IntCounterVec,
    provider_latency: HistogramVec,
    claim_wait: HistogramVec,
    queue_oldest_due: Gauge,
    cleanup_deleted: IntCounterVec,
}

impl PrometheusSink {
    pub fn new(component: &str, host: &str) -> Result<Self, prometheus::Error> {
        let registry = Registry::new();

        let build_info = IntGauge::with_opts(
            opts(
                "notifier_build_info",
                "Build information for this notifier process.",
                component,
                host,
            )
            .const_label("version", env!("CARGO_PKG_VERSION")),
        )?;
        build_info.set(1);
        registry.register(Box::new(build_info))?;

        let notifications_accepted = IntCounterVec::new(
            opts(
                "notifier_notifications_accepted_total",
                "Notifications accepted into the queue, by app.",
                component,
                host,
            ),
            &["app_id"],
        )?;
        registry.register(Box::new(notifications_accepted.clone()))?;

        let notifications_replayed = IntCounterVec::new(
            opts(
                "notifier_notifications_replayed_total",
                "Idempotent notification replays, by app.",
                component,
                host,
            ),
            &["app_id"],
        )?;
        registry.register(Box::new(notifications_replayed.clone()))?;

        let rate_limited = IntCounterVec::new(
            opts(
                "notifier_rate_limited_total",
                "Requests rejected by the per-replica token bucket, by app.",
                component,
                host,
            ),
            &["app_id"],
        )?;
        registry.register(Box::new(rate_limited.clone()))?;

        let route_resolutions = IntCounterVec::new(
            opts(
                "notifier_route_resolutions_total",
                "Intake routing outcomes.",
                component,
                host,
            ),
            &["outcome"],
        )?;
        registry.register(Box::new(route_resolutions.clone()))?;

        let deliveries = IntCounterVec::new(
            opts(
                "notifier_deliveries_total",
                "Delivery attempts by channel and result.",
                component,
                host,
            ),
            &["channel", "outcome"],
        )?;
        registry.register(Box::new(deliveries.clone()))?;

        let retries = IntCounterVec::new(
            opts(
                "notifier_retries_total",
                "Retries scheduled by channel.",
                component,
                host,
            ),
            &["channel"],
        )?;
        registry.register(Box::new(retries.clone()))?;

        let provider_latency = HistogramVec::new(
            histogram_opts(
                "notifier_provider_latency_seconds",
                "Provider send latency by channel.",
                component,
                host,
            )
            .buckets(LATENCY_BUCKETS.to_vec()),
            &["channel"],
        )?;
        registry.register(Box::new(provider_latency.clone()))?;

        let claim_wait = HistogramVec::new(
            histogram_opts(
                "notifier_claim_wait_seconds",
                "Time between a delivery becoming due and being claimed, by channel.",
                component,
                host,
            )
            .buckets(WAIT_BUCKETS.to_vec()),
            &["channel"],
        )?;
        registry.register(Box::new(claim_wait.clone()))?;

        let queue_oldest_due = Gauge::with_opts(opts(
            "notifier_queue_oldest_due_seconds",
            "Age in seconds of the oldest due queued delivery.",
            component,
            host,
        ))?;
        registry.register(Box::new(queue_oldest_due.clone()))?;

        let cleanup_deleted = IntCounterVec::new(
            opts(
                "notifier_cleanup_deleted_rows_total",
                "Rows removed by retention cleanup, by relation.",
                component,
                host,
            ),
            &["relation"],
        )?;
        registry.register(Box::new(cleanup_deleted.clone()))?;

        Ok(Self {
            registry,
            notifications_accepted,
            notifications_replayed,
            rate_limited,
            route_resolutions,
            deliveries,
            retries,
            provider_latency,
            claim_wait,
            queue_oldest_due,
            cleanup_deleted,
        })
    }
}

impl MetricsSink for PrometheusSink {
    fn notification_accepted(&self, app_id: &str) {
        self.notifications_accepted
            .with_label_values(&[app_id])
            .inc();
    }

    fn notification_replayed(&self, app_id: &str) {
        self.notifications_replayed
            .with_label_values(&[app_id])
            .inc();
    }

    fn rate_limited(&self, app_id: &str) {
        self.rate_limited.with_label_values(&[app_id]).inc();
    }

    fn route_resolution(&self, outcome: RouteOutcome) {
        self.route_resolutions
            .with_label_values(&[outcome.as_str()])
            .inc();
    }

    fn delivery_outcome(&self, channel: Channel, outcome: DeliveryResult) {
        self.deliveries
            .with_label_values(&[channel.as_str(), outcome.as_str()])
            .inc();
    }

    fn retry_scheduled(&self, channel: Channel) {
        self.retries.with_label_values(&[channel.as_str()]).inc();
    }

    fn provider_latency(&self, channel: Channel, elapsed: Duration) {
        self.provider_latency
            .with_label_values(&[channel.as_str()])
            .observe(elapsed.as_secs_f64());
    }

    fn claim_wait(&self, channel: Channel, elapsed: Duration) {
        self.claim_wait
            .with_label_values(&[channel.as_str()])
            .observe(elapsed.as_secs_f64());
    }

    fn queue_oldest_due_seconds(&self, seconds: f64) {
        self.queue_oldest_due.set(seconds.max(0.0));
    }

    fn cleanup_deleted(&self, relation: &str, count: u64) {
        self.cleanup_deleted
            .with_label_values(&[relation])
            .inc_by(count);
    }

    fn render(&self) -> Option<Exposition> {
        let encoder = TextEncoder::new();
        let mut buffer = Vec::new();
        if let Err(err) = encoder.encode(&self.registry.gather(), &mut buffer) {
            tracing::error!(error = %err, "prometheus exposition failed");
            return None;
        }

        Some(Exposition {
            content_type: encoder.format_type().to_string(),
            body: String::from_utf8_lossy(&buffer).into_owned(),
        })
    }
}

fn opts(name: &str, help: &str, component: &str, host: &str) -> Opts {
    Opts::new(name, help)
        .const_label("component", component)
        .const_label("host", host)
}

fn histogram_opts(name: &str, help: &str, component: &str, host: &str) -> HistogramOpts {
    HistogramOpts::new(name, help)
        .const_label("component", component)
        .const_label("host", host)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_line(text: &str, metric: &str, needles: &[&str]) {
        let found = text.lines().any(|line| {
            line.starts_with(metric) && needles.iter().all(|needle| line.contains(needle))
        });
        assert!(found, "missing {metric} with {needles:?} in:\n{text}");
    }

    #[test]
    fn api_metrics_include_component_and_host() {
        let sink = PrometheusSink::new("api", "api-host-1").expect("sink");
        sink.notification_accepted("default");
        sink.notification_replayed("default");
        sink.rate_limited("default");
        sink.route_resolution(RouteOutcome::Matched);
        sink.route_resolution(RouteOutcome::NoRoute);

        let text = sink.render().expect("exposition").body;
        assert_line(
            &text,
            "notifier_build_info",
            &[
                "component=\"api\"",
                "host=\"api-host-1\"",
                "version=\"0.1.0\"",
            ],
        );
        assert_line(
            &text,
            "notifier_notifications_accepted_total",
            &[
                "app_id=\"default\"",
                "component=\"api\"",
                "host=\"api-host-1\"",
            ],
        );
        assert_line(
            &text,
            "notifier_notifications_replayed_total",
            &["app_id=\"default\""],
        );
        assert_line(
            &text,
            "notifier_rate_limited_total",
            &["app_id=\"default\""],
        );
        assert_line(
            &text,
            "notifier_route_resolutions_total",
            &["outcome=\"matched\""],
        );
        assert_line(
            &text,
            "notifier_route_resolutions_total",
            &["outcome=\"no_route\""],
        );
    }

    #[test]
    fn worker_metrics_include_outcomes_histograms_and_host() {
        let sink = PrometheusSink::new("worker", "worker-host-1").expect("sink");
        sink.delivery_outcome(Channel::Email, DeliveryResult::Delivered);
        sink.delivery_outcome(Channel::Sms, DeliveryResult::Retry);
        sink.retry_scheduled(Channel::Sms);
        sink.provider_latency(Channel::Webhook, Duration::from_millis(250));
        sink.claim_wait(Channel::Webhook, Duration::from_secs(2));
        sink.queue_oldest_due_seconds(2.5);
        sink.cleanup_deleted("notifications", 3);

        let text = sink.render().expect("exposition").body;
        assert_line(
            &text,
            "notifier_deliveries_total",
            &[
                "channel=\"email\"",
                "outcome=\"delivered\"",
                "component=\"worker\"",
                "host=\"worker-host-1\"",
            ],
        );
        assert_line(
            &text,
            "notifier_deliveries_total",
            &["channel=\"sms\"", "outcome=\"retry\""],
        );
        assert_line(&text, "notifier_retries_total", &["channel=\"sms\""]);
        assert!(text.contains("notifier_provider_latency_seconds_bucket"));
        assert!(text.contains("notifier_claim_wait_seconds_bucket"));
        assert_line(
            &text,
            "notifier_queue_oldest_due_seconds",
            &["component=\"worker\"", "host=\"worker-host-1\"", "2.5"],
        );
        assert_line(
            &text,
            "notifier_cleanup_deleted_rows_total",
            &["relation=\"notifications\"", "3"],
        );
    }

    #[test]
    fn content_type_is_the_prometheus_text_format() {
        let sink = PrometheusSink::new("api", "host").expect("sink");
        let exposition = sink.render().expect("exposition");
        assert_eq!(exposition.content_type, "text/plain; version=0.0.4");
    }
}
