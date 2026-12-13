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
    domain::{Action, Channel, RoutingRule, TemplateVersion},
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
