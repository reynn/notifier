//! Shared domain types for notifications, deliveries, templates, and rules.

use std::{collections::BTreeMap, fmt, str::FromStr};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Discord,
    Email,
    Sms,
    Webhook,
}

impl Channel {
    pub const ALL: [Channel; 4] = [
        Channel::Discord,
        Channel::Email,
        Channel::Sms,
        Channel::Webhook,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discord => "discord",
            Self::Email => "email",
            Self::Sms => "sms",
            Self::Webhook => "webhook",
        }
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Channel {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "discord" => Ok(Self::Discord),
            "email" => Ok(Self::Email),
            "sms" => Ok(Self::Sms),
            "webhook" => Ok(Self::Webhook),
            other => Err(format!(
                "unknown channel '{other}'; expected one of discord, email, sms, webhook"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryStatus {
    Queued,
    Sending,
    Delivered,
    Dead,
}

impl DeliveryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Sending => "sending",
            Self::Delivered => "delivered",
            Self::Dead => "dead",
        }
    }
}

impl FromStr for DeliveryStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "queued" => Ok(Self::Queued),
            "sending" => Ok(Self::Sending),
            "delivered" => Ok(Self::Delivered),
            "dead" => Ok(Self::Dead),
            other => Err(format!("unknown delivery status '{other}'")),
        }
    }
}

/// One resolved channel target produced by a routing action.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    pub channel: Channel,
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TemplateVersion {
    pub id: Uuid,
    pub app_id: String,
    pub name: String,
    pub version: i32,
    pub subject: Option<String>,
    pub default_body: String,
    pub channel_bodies: BTreeMap<Channel, String>,
    pub is_current: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoutingRule {
    pub id: Uuid,
    pub app_id: String,
    pub event: String,
    pub rule_set_version: i32,
    pub priority: i32,
    #[serde(rename = "match")]
    pub match_value: Value,
    pub actions: Vec<Action>,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Caller-supplied recipient context. Routing rules match against this object,
/// and actions resolve their `to` path here. It is app-scoped data, never a
/// directory entry.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipient {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub phone: Option<String>,
    #[serde(default)]
    pub discord_id: Option<String>,
    #[serde(default = "empty_object")]
    pub attributes: Value,
}

fn empty_object() -> Value {
    Value::Object(serde_json::Map::new())
}

#[derive(Debug, Clone)]
pub struct Notification {
    pub id: Uuid,
    pub app_id: String,
    pub idempotency_key: Option<String>,
    pub request_hash: String,
    pub event: String,
    pub template_name: String,
    pub template_version: i32,
    pub recipient: Option<Value>,
    pub data: Value,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct Delivery {
    pub id: Uuid,
    pub notification_id: Uuid,
    pub app_id: String,
    pub routing_rule_id: Option<Uuid>,
    pub channel: Channel,
    pub endpoint_id: String,
    pub recipient: Option<String>,
    pub status: DeliveryStatus,
    pub attempt_count: i32,
    pub next_attempt_at: DateTime<Utc>,
    pub last_error: Option<String>,
}
