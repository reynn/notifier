//! SQL for templates and routing rules.
//!
//! Control-plane writes take a transaction-scoped advisory lock keyed by the
//! logical object, so concurrent replacements cannot interleave versions.

use std::collections::BTreeMap;
use std::str::FromStr;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    domain::{
        Action, Channel, Delivery, DeliveryStatus, Notification, RoutingRule, TemplateVersion,
    },
    routing::NewRule,
    templates::NewTemplate,
};

#[derive(sqlx::FromRow)]
struct TemplateRow {
    id: Uuid,
    app_id: String,
    name: String,
    version: i32,
    subject: Option<String>,
    default_body: String,
    channel_bodies: Value,
    is_current: bool,
    created_at: DateTime<Utc>,
}

impl TryFrom<TemplateRow> for TemplateVersion {
    type Error = anyhow::Error;

    fn try_from(row: TemplateRow) -> Result<Self> {
        let mut channel_bodies = BTreeMap::new();
        if let Some(object) = row.channel_bodies.as_object() {
            for (key, value) in object {
                let channel = Channel::from_str(key)
                    .map_err(|err| anyhow::anyhow!("template row has {err}"))?;
                let body = value.as_str().ok_or_else(|| {
                    anyhow::anyhow!("template row channel body {key} is not a string")
                })?;
                channel_bodies.insert(channel, body.to_string());
            }
        }

        Ok(Self {
            id: row.id,
            app_id: row.app_id,
            name: row.name,
            version: row.version,
            subject: row.subject,
            default_body: row.default_body,
            channel_bodies,
            is_current: row.is_current,
            created_at: row.created_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct RuleRow {
    id: Uuid,
    app_id: String,
    event: String,
    rule_set_version: i32,
    priority: i32,
    match_value: Value,
    actions: Value,
    enabled: bool,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl TryFrom<RuleRow> for RoutingRule {
    type Error = anyhow::Error;

    fn try_from(row: RuleRow) -> Result<Self> {
        let actions: Vec<Action> = serde_json::from_value(row.actions)
            .context("stored rule actions are not valid actions")?;
        Ok(Self {
            id: row.id,
            app_id: row.app_id,
            event: row.event,
            rule_set_version: row.rule_set_version,
            priority: row.priority,
            match_value: row.match_value,
            actions,
            enabled: row.enabled,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

const TEMPLATE_COLUMNS: &str =
    "id, app_id, name, version, subject, default_body, channel_bodies, is_current, created_at";

const NOTIFICATION_COLUMNS: &str = "id, app_id, idempotency_key, request_hash, event, template_name, template_version, recipient, data, created_at";

const DELIVERY_COLUMNS: &str = "id, notification_id, app_id, routing_rule_id, channel, endpoint_id, recipient, status, attempt_count, next_attempt_at, last_error";

/// Inserts the next immutable template version. When `activate` is true the
/// prior current row is demoted in the same transaction.
pub async fn create_template_version(
    pool: &PgPool,
    app_id: &str,
    template: &NewTemplate,
) -> Result<TemplateVersion> {
    let mut tx = pool.begin().await.context("begin template transaction")?;

    let lock_key = format!("notifier:template:{app_id}:{}", template.name);
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(&lock_key)
        .execute(&mut *tx)
        .await
        .context("acquire template lock")?;

    let next_version: i32 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(version), 0) + 1 FROM templates WHERE app_id = $1 AND name = $2",
    )
    .bind(app_id)
    .bind(&template.name)
    .fetch_one(&mut *tx)
    .await
    .context("compute next template version")?;

    if template.activate {
        sqlx::query(
            "UPDATE templates SET is_current = false
             WHERE app_id = $1 AND name = $2 AND is_current",
        )
        .bind(app_id)
        .bind(&template.name)
        .execute(&mut *tx)
        .await
        .context("demote current template version")?;
    }

    let channel_bodies =
        serde_json::to_value(&template.channel_bodies).context("serialize channel bodies")?;

    let row = sqlx::query_as::<_, TemplateRow>(&format!(
        "INSERT INTO templates
           (id, app_id, name, version, subject, default_body, channel_bodies, is_current)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         RETURNING {TEMPLATE_COLUMNS}"
    ))
    .bind(Uuid::now_v7())
    .bind(app_id)
    .bind(&template.name)
    .bind(next_version)
    .bind(&template.subject)
    .bind(&template.default_body)
    .bind(channel_bodies)
    .bind(template.activate)
    .fetch_one(&mut *tx)
    .await
    .context("insert template version")?;

    tx.commit().await.context("commit template transaction")?;
    row.try_into()
}

pub async fn get_current_template(
    pool: &PgPool,
    app_id: &str,
    name: &str,
) -> Result<Option<TemplateVersion>> {
    let row = sqlx::query_as::<_, TemplateRow>(&format!(
        "SELECT {TEMPLATE_COLUMNS} FROM templates
         WHERE app_id = $1 AND name = $2 AND is_current
         ORDER BY version DESC LIMIT 1"
    ))
    .bind(app_id)
    .bind(name)
    .fetch_optional(pool)
    .await
    .context("read current template")?;

    row.map(TryInto::try_into).transpose()
}

pub async fn get_template_version(
    pool: &PgPool,
    app_id: &str,
    name: &str,
    version: i32,
) -> Result<Option<TemplateVersion>> {
    let row = sqlx::query_as::<_, TemplateRow>(&format!(
        "SELECT {TEMPLATE_COLUMNS} FROM templates
         WHERE app_id = $1 AND name = $2 AND version = $3"
    ))
    .bind(app_id)
    .bind(name)
    .bind(version)
    .fetch_optional(pool)
    .await
    .context("read template version")?;

    row.map(TryInto::try_into).transpose()
}

/// Replaces the active rule set for an event with a new version.
///
/// Prior rows are disabled, not deleted, so `deliveries.routing_rule_id` can
/// still resolve to the rule that produced a target. Returns the new version.
pub async fn replace_rule_set(
    pool: &PgPool,
    app_id: &str,
    event: &str,
    rules: &[NewRule],
) -> Result<i32> {
    let mut tx = pool.begin().await.context("begin rule-set transaction")?;

    let lock_key = format!("notifier:routing-rules:{app_id}:{event}");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(&lock_key)
        .execute(&mut *tx)
        .await
        .context("acquire rule-set lock")?;

    let next_version: i32 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(rule_set_version), 0) + 1
         FROM routing_rules WHERE app_id = $1 AND event = $2",
    )
    .bind(app_id)
    .bind(event)
    .fetch_one(&mut *tx)
    .await
    .context("compute next rule-set version")?;

    sqlx::query(
        "UPDATE routing_rules SET enabled = false, updated_at = now()
         WHERE app_id = $1 AND event = $2 AND enabled",
    )
    .bind(app_id)
    .bind(event)
    .execute(&mut *tx)
    .await
    .context("disable prior rule set")?;

    for rule in rules {
        let actions = serde_json::to_value(&rule.actions).context("serialize rule actions")?;
        sqlx::query(
            "INSERT INTO routing_rules
               (id, app_id, event, rule_set_version, priority, match, actions, enabled)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(Uuid::now_v7())
        .bind(app_id)
        .bind(event)
        .bind(next_version)
        .bind(rule.priority)
        .bind(&rule.match_value)
        .bind(actions)
        .bind(rule.enabled)
        .execute(&mut *tx)
        .await
        .context("insert routing rule")?;
    }

    tx.commit().await.context("commit rule-set transaction")?;
    Ok(next_version)
}

pub async fn get_active_rules(
    pool: &PgPool,
    app_id: &str,
    event: &str,
) -> Result<Vec<RoutingRule>> {
    let rows = sqlx::query_as::<_, RuleRow>(
        "SELECT id, app_id, event, rule_set_version, priority,
                match AS match_value, actions, enabled, created_at, updated_at
         FROM routing_rules
         WHERE app_id = $1 AND event = $2 AND enabled
         ORDER BY priority ASC",
    )
    .bind(app_id)
    .bind(event)
    .fetch_all(pool)
    .await
    .context("read active routing rules")?;

    rows.into_iter().map(TryInto::try_into).collect()
}

#[derive(sqlx::FromRow)]
struct NotificationRow {
    id: Uuid,
    app_id: String,
    idempotency_key: Option<String>,
    request_hash: String,
    event: String,
    template_name: String,
    template_version: i32,
    recipient: Option<Value>,
    data: Value,
    created_at: DateTime<Utc>,
}

impl From<NotificationRow> for Notification {
    fn from(row: NotificationRow) -> Self {
        Self {
            id: row.id,
            app_id: row.app_id,
            idempotency_key: row.idempotency_key,
            request_hash: row.request_hash,
            event: row.event,
            template_name: row.template_name,
            template_version: row.template_version,
            recipient: row.recipient,
            data: row.data,
            created_at: row.created_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct DeliveryRow {
    id: Uuid,
    notification_id: Uuid,
    app_id: String,
    routing_rule_id: Option<Uuid>,
    channel: String,
    endpoint_id: String,
    recipient: Option<String>,
    status: String,
    attempt_count: i32,
    next_attempt_at: DateTime<Utc>,
    last_error: Option<String>,
}

impl TryFrom<DeliveryRow> for Delivery {
    type Error = anyhow::Error;

    fn try_from(row: DeliveryRow) -> Result<Self> {
        let channel = Channel::from_str(&row.channel)
            .map_err(|err| anyhow::anyhow!("stored delivery has {err}"))?;
        let status = DeliveryStatus::from_str(&row.status)
            .map_err(|err| anyhow::anyhow!("stored delivery has {err}"))?;
        Ok(Self {
            id: row.id,
            notification_id: row.notification_id,
            app_id: row.app_id,
            routing_rule_id: row.routing_rule_id,
            channel,
            endpoint_id: row.endpoint_id,
            recipient: row.recipient,
            status,
            attempt_count: row.attempt_count,
            next_attempt_at: row.next_attempt_at,
            last_error: row.last_error,
        })
    }
}

/// A notification ready to insert. Delivery ids and resolved recipients are
/// computed before the transaction starts.
#[derive(Debug, Clone)]
pub struct NewNotification {
    pub id: Uuid,
    pub app_id: String,
    pub idempotency_key: Option<String>,
    pub request_hash: String,
    pub event: String,
    pub template_name: String,
    pub template_version: i32,
    pub recipient: Option<Value>,
    pub data: Value,
}

#[derive(Debug, Clone)]
pub struct NewDelivery {
    pub id: Uuid,
    pub routing_rule_id: Option<Uuid>,
    pub channel: Channel,
    pub endpoint_id: String,
    pub recipient: Option<String>,
}

#[derive(Debug)]
pub enum InsertOutcome {
    /// The notification and all deliveries were inserted.
    Inserted(Uuid),
    /// An idempotency key already existed. The stored notification is returned
    /// so the caller can compare request hashes.
    Replay(Notification),
}

/// Inserts the notification and its deliveries in one transaction. When an
/// idempotency key is supplied, a concurrent duplicate blocks on the unique
/// index and then observes the committed row instead of inserting again.
pub async fn insert_notification_with_deliveries(
    pool: &PgPool,
    notification: &NewNotification,
    deliveries: &[NewDelivery],
) -> Result<InsertOutcome> {
    let mut tx = pool.begin().await.context("begin intake transaction")?;

    let inserted: Option<Uuid> = match &notification.idempotency_key {
        Some(_) => sqlx::query_scalar(
            "INSERT INTO notifications
                   (id, app_id, idempotency_key, request_hash, event,
                    template_name, template_version, recipient, data)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                 ON CONFLICT (app_id, idempotency_key)
                   WHERE idempotency_key IS NOT NULL
                   DO NOTHING
                 RETURNING id",
        )
        .bind(notification.id)
        .bind(&notification.app_id)
        .bind(&notification.idempotency_key)
        .bind(&notification.request_hash)
        .bind(&notification.event)
        .bind(&notification.template_name)
        .bind(notification.template_version)
        .bind(&notification.recipient)
        .bind(&notification.data)
        .fetch_optional(&mut *tx)
        .await
        .context("insert notification")?,
        None => sqlx::query_scalar(
            "INSERT INTO notifications
                   (id, app_id, idempotency_key, request_hash, event,
                    template_name, template_version, recipient, data)
                 VALUES ($1, $2, NULL, $3, $4, $5, $6, $7, $8)
                 RETURNING id",
        )
        .bind(notification.id)
        .bind(&notification.app_id)
        .bind(&notification.request_hash)
        .bind(&notification.event)
        .bind(&notification.template_name)
        .bind(notification.template_version)
        .bind(&notification.recipient)
        .bind(&notification.data)
        .fetch_optional(&mut *tx)
        .await
        .context("insert notification")?,
    };

    if let Some(id) = inserted {
        for delivery in deliveries {
            sqlx::query(
                "INSERT INTO deliveries
                   (id, notification_id, app_id, routing_rule_id, channel,
                    endpoint_id, recipient, status)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, 'queued')",
            )
            .bind(delivery.id)
            .bind(id)
            .bind(&notification.app_id)
            .bind(delivery.routing_rule_id)
            .bind(delivery.channel.as_str())
            .bind(&delivery.endpoint_id)
            .bind(&delivery.recipient)
            .execute(&mut *tx)
            .await
            .context("insert delivery")?;
        }

        tx.commit().await.context("commit intake transaction")?;
        return Ok(InsertOutcome::Inserted(id));
    }

    // The unique index rejected the insert: return the winning row.
    let key = notification
        .idempotency_key
        .as_deref()
        .context("idempotency key disappeared during intake")?;
    let row = sqlx::query_as::<_, NotificationRow>(&format!(
        "SELECT {NOTIFICATION_COLUMNS} FROM notifications
         WHERE app_id = $1 AND idempotency_key = $2"
    ))
    .bind(&notification.app_id)
    .bind(key)
    .fetch_one(&mut *tx)
    .await
    .context("read replayed notification")?;

    tx.commit().await.context("commit replay transaction")?;
    Ok(InsertOutcome::Replay(row.into()))
}

/// Finds the first enabled rule whose `match` is contained by the routing
/// context, in ascending priority order.
pub async fn find_matching_rule(
    pool: &PgPool,
    app_id: &str,
    event: &str,
    context: &Value,
) -> Result<Option<RoutingRule>> {
    let row = sqlx::query_as::<_, RuleRow>(
        "SELECT id, app_id, event, rule_set_version, priority,
                match AS match_value, actions, enabled, created_at, updated_at
         FROM routing_rules
         WHERE app_id = $1 AND event = $2 AND enabled AND match <@ $3::jsonb
         ORDER BY priority ASC
         LIMIT 1",
    )
    .bind(app_id)
    .bind(event)
    .bind(context)
    .fetch_optional(pool)
    .await
    .context("resolve routing rule")?;

    row.map(TryInto::try_into).transpose()
}

pub async fn find_notification_by_idempotency_key(
    pool: &PgPool,
    app_id: &str,
    key: &str,
) -> Result<Option<Notification>> {
    let row = sqlx::query_as::<_, NotificationRow>(&format!(
        "SELECT {NOTIFICATION_COLUMNS} FROM notifications
         WHERE app_id = $1 AND idempotency_key = $2"
    ))
    .bind(app_id)
    .bind(key)
    .fetch_optional(pool)
    .await
    .context("read notification by idempotency key")?;

    Ok(row.map(Into::into))
}

pub async fn get_notification(
    pool: &PgPool,
    app_id: &str,
    id: Uuid,
) -> Result<Option<Notification>> {
    let row = sqlx::query_as::<_, NotificationRow>(&format!(
        "SELECT {NOTIFICATION_COLUMNS} FROM notifications WHERE app_id = $1 AND id = $2"
    ))
    .bind(app_id)
    .bind(id)
    .fetch_optional(pool)
    .await
    .context("read notification")?;

    Ok(row.map(Into::into))
}

pub async fn get_deliveries(
    pool: &PgPool,
    app_id: &str,
    notification_id: Uuid,
) -> Result<Vec<Delivery>> {
    let rows = sqlx::query_as::<_, DeliveryRow>(&format!(
        "SELECT {DELIVERY_COLUMNS} FROM deliveries
         WHERE app_id = $1 AND notification_id = $2
         ORDER BY created_at ASC, id ASC"
    ))
    .bind(app_id)
    .bind(notification_id)
    .fetch_all(pool)
    .await
    .context("read deliveries")?;

    rows.into_iter().map(TryInto::try_into).collect()
}

pub async fn get_delivery(pool: &PgPool, app_id: &str, id: Uuid) -> Result<Option<Delivery>> {
    let row = sqlx::query_as::<_, DeliveryRow>(&format!(
        "SELECT {DELIVERY_COLUMNS} FROM deliveries WHERE app_id = $1 AND id = $2"
    ))
    .bind(app_id)
    .bind(id)
    .fetch_optional(pool)
    .await
    .context("read delivery")?;

    row.map(TryInto::try_into).transpose()
}

/// Resets a dead delivery to queued. Attempt history and attempt count are
/// preserved; the next worker attempt records normally.
pub async fn requeue_delivery(pool: &PgPool, app_id: &str, id: Uuid) -> Result<Option<Delivery>> {
    let row = sqlx::query_as::<_, DeliveryRow>(&format!(
        "UPDATE deliveries SET status = 'queued', next_attempt_at = now(),
                locked_by = NULL, locked_at = NULL, lease_expires_at = NULL,
                updated_at = now()
         WHERE app_id = $1 AND id = $2 AND status = 'dead'
         RETURNING {DELIVERY_COLUMNS}"
    ))
    .bind(app_id)
    .bind(id)
    .fetch_optional(pool)
    .await
    .context("requeue delivery")?;

    row.map(TryInto::try_into).transpose()
}

/// Claims up to `batch_size` due deliveries for one worker, restricted to the
/// channels this worker has drivers for.
///
/// Due rows are `queued` rows whose `next_attempt_at` has passed and `sending`
/// rows whose lease expired. `FOR UPDATE SKIP LOCKED` makes concurrent workers
/// claim disjoint rows without coordination. Rows for channels the worker
/// cannot send stay queued for a capable worker.
pub async fn claim_deliveries(
    pool: &PgPool,
    worker_id: &str,
    batch_size: i64,
    lease_secs: i64,
    channels: &[Channel],
) -> Result<Vec<Delivery>> {
    if channels.is_empty() {
        return Ok(Vec::new());
    }
    let channels: Vec<String> = channels
        .iter()
        .map(|channel| channel.as_str().to_string())
        .collect();

    let rows = sqlx::query_as::<_, DeliveryRow>(
        "WITH due AS (
           SELECT id
           FROM deliveries
           WHERE ((status = 'queued' AND next_attempt_at <= now())
               OR (status = 'sending' AND lease_expires_at < now()))
             AND channel = ANY($4)
           ORDER BY next_attempt_at ASC
           FOR UPDATE SKIP LOCKED
           LIMIT $1
         )
         UPDATE deliveries d
         SET status = 'sending',
             locked_by = $2,
             locked_at = now(),
             lease_expires_at = now() + ($3 * interval '1 second'),
             updated_at = now()
         FROM due
         WHERE d.id = due.id
         RETURNING d.id, d.notification_id, d.app_id, d.routing_rule_id,
                   d.channel, d.endpoint_id, d.recipient, d.status,
                   d.attempt_count, d.next_attempt_at, d.last_error",
    )
    .bind(batch_size)
    .bind(worker_id)
    .bind(lease_secs)
    .bind(&channels)
    .fetch_all(pool)
    .await
    .context("claim deliveries")?;

    rows.into_iter().map(TryInto::try_into).collect()
}

/// The terminal or retry outcome of one provider attempt.
#[derive(Debug, Clone)]
pub enum DeliveryOutcome {
    Delivered {
        provider_ref: Option<String>,
    },
    Retry {
        next_attempt_at: DateTime<Utc>,
        error_code: Option<String>,
        error_message: String,
    },
    Dead {
        error_code: Option<String>,
        error_message: String,
    },
    Exhausted {
        error_code: Option<String>,
        error_message: String,
    },
}

/// Records one attempt and moves the delivery in a short transaction.
///
/// The update is guarded by `locked_by` and `status = 'sending'`. If another
/// worker reclaimed the row after this lease expired, nothing is written and
/// the caller gets `false`.
pub async fn record_delivery_outcome(
    pool: &PgPool,
    delivery_id: Uuid,
    worker_id: &str,
    started_at: DateTime<Utc>,
    outcome: &DeliveryOutcome,
) -> Result<bool> {
    let (status, next_attempt_at, last_error, label, provider_ref, error_code, error_message) =
        match outcome {
            DeliveryOutcome::Delivered { provider_ref } => (
                "delivered",
                None,
                None,
                "delivered",
                provider_ref.as_deref(),
                None,
                None,
            ),
            DeliveryOutcome::Retry {
                next_attempt_at,
                error_code,
                error_message,
            } => (
                "queued",
                Some(*next_attempt_at),
                Some(error_message.as_str()),
                "retryable",
                None,
                error_code.as_deref(),
                Some(error_message.as_str()),
            ),
            DeliveryOutcome::Dead {
                error_code,
                error_message,
            }
            | DeliveryOutcome::Exhausted {
                error_code,
                error_message,
            } => (
                "dead",
                None,
                Some(error_message.as_str()),
                match outcome {
                    DeliveryOutcome::Exhausted { .. } => "exhausted",
                    _ => "permanent",
                },
                None,
                error_code.as_deref(),
                Some(error_message.as_str()),
            ),
        };

    let mut tx = pool.begin().await.context("begin outcome transaction")?;

    let attempt_no: Option<i32> = sqlx::query_scalar(
        "UPDATE deliveries
         SET status = $3,
             attempt_count = attempt_count + 1,
             next_attempt_at = COALESCE($4, next_attempt_at),
             last_error = $5,
             locked_by = NULL,
             locked_at = NULL,
             lease_expires_at = NULL,
             updated_at = now()
         WHERE id = $1 AND locked_by = $2 AND status = 'sending'
         RETURNING attempt_count",
    )
    .bind(delivery_id)
    .bind(worker_id)
    .bind(status)
    .bind(next_attempt_at)
    .bind(last_error)
    .fetch_optional(&mut *tx)
    .await
    .context("update delivery outcome")?;

    let Some(attempt_no) = attempt_no else {
        tx.rollback().await.context("rollback lost lease")?;
        return Ok(false);
    };

    sqlx::query(
        "INSERT INTO delivery_attempts
           (id, delivery_id, attempt_no, started_at, finished_at, outcome,
            provider_ref, error_code, error_message)
         VALUES ($1, $2, $3, $4, now(), $5, $6, $7, $8)",
    )
    .bind(Uuid::now_v7())
    .bind(delivery_id)
    .bind(attempt_no)
    .bind(started_at)
    .bind(label)
    .bind(provider_ref)
    .bind(error_code)
    .bind(error_message)
    .execute(&mut *tx)
    .await
    .context("record delivery attempt")?;

    tx.commit().await.context("commit outcome transaction")?;
    Ok(true)
}

/// Deletes notifications older than the retention window. Deliveries and
/// attempts cascade. Returns the number of deleted notifications.
pub async fn delete_expired_notifications(pool: &PgPool, retention_days: i64) -> Result<u64> {
    let deleted: i64 = sqlx::query_scalar(
        "WITH expired AS (
           DELETE FROM notifications
           WHERE created_at < now() - ($1 * interval '1 day')
           RETURNING id
         )
         SELECT count(*) FROM expired",
    )
    .bind(retention_days)
    .fetch_one(pool)
    .await
    .context("delete expired notifications")?;

    Ok(deleted.max(0) as u64)
}

/// Age in seconds of the oldest queued delivery that is currently due. Returns
/// 0 when the queue is empty or every queued row is scheduled in the future.
pub async fn oldest_queued_age_seconds(pool: &PgPool) -> Result<f64> {
    let age: f64 = sqlx::query_scalar(
        "SELECT COALESCE(GREATEST(0, EXTRACT(EPOCH FROM now() - min(next_attempt_at))), 0)::double precision
         FROM deliveries
         WHERE status = 'queued'",
    )
    .fetch_one(pool)
    .await
    .context("read oldest queued delivery age")?;

    Ok(age)
}
