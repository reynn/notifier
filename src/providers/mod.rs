//! Provider boundary.
//!
//! The worker owns claiming, rendering, retry policy, and attempt recording.
//! A driver owns exactly one provider call and the retryable/permanent
//! classification for that provider's errors.

pub mod discord;
pub mod email;
pub mod http;
pub mod sms;
pub mod webhook;

use std::{collections::HashMap, sync::Arc, time::Duration};

use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

use crate::{config::EndpointConfig, domain::Channel};

/// Everything a driver may need to render and address one message. Recipient
/// addresses are already resolved; drivers never read the database.
#[derive(Debug, Clone)]
pub struct RenderedMessage {
    pub notification_id: Uuid,
    pub delivery_id: Uuid,
    pub event: String,
    pub template_name: String,
    pub template_version: i32,
    pub data: Value,
    pub subject: Option<String>,
    pub body: String,
}

/// The deployment endpoint plus the resolved recipient for this delivery.
/// Secrets stay referenced by environment-variable name; drivers resolve them.
#[derive(Debug, Clone)]
pub struct ResolvedTarget {
    pub app_id: String,
    pub endpoint_id: String,
    pub channel: Channel,
    pub recipient: Option<String>,
    pub endpoint: EndpointConfig,
}

#[derive(Debug, Clone, Default)]
pub struct Receipt {
    /// Provider-side identifier suitable for incident review, never used for
    /// routing or dedupe by the worker.
    pub provider_ref: Option<String>,
}

/// A provider failure, classified beside the provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverError {
    pub code: &'static str,
    pub retryable: bool,
    pub message: String,
    /// When the provider asks for a longer wait than normal backoff (for
    /// example `Retry-After`), the worker respects it.
    pub retry_after: Option<Duration>,
}

impl DriverError {
    pub fn retryable(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            retryable: true,
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn permanent(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            retryable: false,
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn with_retry_after(mut self, after: Duration) -> Self {
        self.retry_after = Some(after);
        self
    }
}

#[async_trait]
pub trait ChannelDriver: Send + Sync {
    fn channel(&self) -> Channel;

    async fn send(
        &self,
        message: &RenderedMessage,
        target: &ResolvedTarget,
    ) -> Result<Receipt, DriverError>;
}

/// Channel-to-driver lookup. The worker treats a channel with no driver as a
/// permanent delivery error, and it refuses to claim at all when the registry
/// is empty (a deployment that cannot send anything).
#[derive(Clone, Default)]
pub struct DriverRegistry {
    drivers: HashMap<Channel, Arc<dyn ChannelDriver>>,
}

impl DriverRegistry {
    pub fn new(drivers: Vec<Arc<dyn ChannelDriver>>) -> Self {
        let mut map = HashMap::new();
        for driver in drivers {
            map.insert(driver.channel(), driver);
        }
        Self { drivers: map }
    }

    pub fn empty() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.drivers.is_empty()
    }

    pub fn len(&self) -> usize {
        self.drivers.len()
    }

    pub fn get(&self, channel: Channel) -> Option<&Arc<dyn ChannelDriver>> {
        self.drivers.get(&channel)
    }

    pub fn channels(&self) -> Vec<Channel> {
        let mut channels: Vec<Channel> = self.drivers.keys().copied().collect();
        channels.sort();
        channels
    }
}
