//! Per-replica, per-app token bucket.
//!
//! This is a protective limit, not a global quota: each API process keeps its
//! own buckets, so N replicas allow roughly N times the configured rate. It
//! protects SMS cost and database load without adding a shared dependency.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

#[derive(Debug)]
struct Bucket {
    tokens: f64,
    last_refill: Instant,
}

#[derive(Debug)]
pub struct RateLimiter {
    rate_per_second: f64,
    burst: f64,
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl RateLimiter {
    pub fn new(requests_per_minute: u32, burst: u32) -> Self {
        Self {
            rate_per_second: f64::from(requests_per_minute.max(1)) / 60.0,
            burst: f64::from(burst.max(1)),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Attempts to spend one token for `app_id`. On exhaustion returns the
    /// whole seconds a caller should wait before retrying.
    pub fn check(&self, app_id: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let bucket = buckets.entry(app_id.to_string()).or_insert_with(|| Bucket {
            tokens: self.burst,
            last_refill: now,
        });

        let elapsed = now.duration_since(bucket.last_refill).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.rate_per_second).min(self.burst);
        bucket.last_refill = now;

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            let seconds = ((1.0 - bucket.tokens) / self.rate_per_second).ceil();
            Err(seconds.max(1.0) as u64)
        }
    }

    /// Number of tracked apps. Exposed for tests and diagnostics only.
    pub fn tracked_apps(&self) -> usize {
        self.buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_is_spent_then_rejected_with_retry_after() {
        let limiter = RateLimiter::new(1, 2);
        assert!(limiter.check("app-a").is_ok());
        assert!(limiter.check("app-a").is_ok());
        let retry_after = limiter.check("app-a").unwrap_err();
        assert!((1..=60).contains(&retry_after), "{retry_after}");
    }

    #[test]
    fn apps_have_independent_buckets() {
        let limiter = RateLimiter::new(1, 1);
        assert!(limiter.check("app-a").is_ok());
        assert!(limiter.check("app-a").is_err());
        assert!(limiter.check("app-b").is_ok());
        assert_eq!(limiter.tracked_apps(), 2);
    }
}
