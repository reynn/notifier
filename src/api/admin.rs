//! Admin API: template versions and routing rule sets.
//!
//! Every handler derives the app from the bearer token, validates before
//! writing, and never mutates an existing version in place.

use std::{collections::BTreeMap, str::FromStr};

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    api::{ApiJson, AppState},
    auth::AdminAuth,
    domain::{Action, Channel, RoutingRule, TemplateVersion},
    error::ApiError,
    routing::{self, RuleInput, RuleSetError},
    store,
    templates::{self, NewTemplate},
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateUpsert {
    #[serde(default)]
    pub subject: Option<String>,
    pub default_body: String,
    #[serde(default)]
    pub channel_bodies: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub activate: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleSetRequest {
    pub rules: Vec<RuleInput>,
}

#[derive(Debug, Serialize)]
pub struct TemplateWriteResponse {
    pub name: String,
    pub version: i32,
    pub is_current: bool,
}

#[derive(Debug, Serialize)]
pub struct TemplateResponse {
    pub name: String,
    pub version: i32,
    pub subject: Option<String>,
    pub default_body: String,
    pub channel_bodies: BTreeMap<Channel, String>,
    pub is_current: bool,
    pub created_at: DateTime<Utc>,
}

impl From<TemplateVersion> for TemplateResponse {
    fn from(template: TemplateVersion) -> Self {
        Self {
            name: template.name,
            version: template.version,
            subject: template.subject,
            default_body: template.default_body,
            channel_bodies: template.channel_bodies,
            is_current: template.is_current,
            created_at: template.created_at,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct RuleView {
    pub id: uuid::Uuid,
    pub priority: i32,
    #[serde(rename = "match")]
    pub match_value: Value,
    pub actions: Vec<Action>,
    pub enabled: bool,
}

impl From<RoutingRule> for RuleView {
    fn from(rule: RoutingRule) -> Self {
        Self {
            id: rule.id,
            priority: rule.priority,
            match_value: rule.match_value,
            actions: rule.actions,
            enabled: rule.enabled,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct RuleSetResponse {
    pub event: String,
    pub rule_set_version: i32,
    pub rules: Vec<RuleView>,
}

#[derive(Debug, Serialize)]
pub struct RuleSetWriteResponse {
    pub event: String,
    pub rule_set_version: i32,
    pub rules: usize,
}

/// `PUT /v1/templates/{name}`
pub async fn put_template(
    State(state): State<AppState>,
    AdminAuth(auth): AdminAuth,
    Path(name): Path<String>,
    ApiJson(body): ApiJson<TemplateUpsert>,
) -> Result<(StatusCode, Json<TemplateWriteResponse>), ApiError> {
    validate_identifier(&name, "template name")?;

    let mut channel_bodies = BTreeMap::new();
    for (key, value) in body.channel_bodies {
        let channel = Channel::from_str(&key).map_err(|err| {
            ApiError::unprocessable("template_invalid", format!("unknown channel key: {err}"))
        })?;
        channel_bodies.insert(channel, value);
    }

    let new = NewTemplate {
        name: name.clone(),
        subject: body.subject,
        default_body: body.default_body,
        channel_bodies,
        activate: body.activate,
    };

    templates::validate(&new)
        .map_err(|err| ApiError::unprocessable("template_invalid", err.to_string()))?;

    let created = store::postgres::create_template_version(&state.pool, &auth.app_id, &new).await?;

    Ok((
        StatusCode::CREATED,
        Json(TemplateWriteResponse {
            name: created.name,
            version: created.version,
            is_current: created.is_current,
        }),
    ))
}

/// `GET /v1/templates/{name}`
pub async fn get_template(
    State(state): State<AppState>,
    AdminAuth(auth): AdminAuth,
    Path(name): Path<String>,
) -> Result<Json<TemplateResponse>, ApiError> {
    let template = store::postgres::get_current_template(&state.pool, &auth.app_id, &name)
        .await?
        .ok_or_else(|| {
            ApiError::not_found(
                "template_not_found",
                format!("template '{name}' has no current version"),
            )
        })?;

    Ok(Json(template.into()))
}

/// `GET /v1/templates/{name}/versions/{version}`
pub async fn get_template_version(
    State(state): State<AppState>,
    AdminAuth(auth): AdminAuth,
    Path((name, version)): Path<(String, i32)>,
) -> Result<Json<TemplateResponse>, ApiError> {
    if version <= 0 {
        return Err(ApiError::not_found(
            "template_not_found",
            format!("template '{name}' has no version {version}"),
        ));
    }

    let template = store::postgres::get_template_version(&state.pool, &auth.app_id, &name, version)
        .await?
        .ok_or_else(|| {
            ApiError::not_found(
                "template_not_found",
                format!("template '{name}' has no version {version}"),
            )
        })?;

    Ok(Json(template.into()))
}

/// `PUT /v1/routing-rules/{event}`
pub async fn put_rules(
    State(state): State<AppState>,
    AdminAuth(auth): AdminAuth,
    Path(event): Path<String>,
    ApiJson(body): ApiJson<RuleSetRequest>,
) -> Result<Json<RuleSetWriteResponse>, ApiError> {
    validate_identifier(&event, "event")?;

    let rules = routing::validate_rule_set(
        &state.config.endpoints,
        &auth.app_id,
        &body.rules,
        state.config.server.max_actions_per_rule,
    )
    .map_err(map_rule_set_error)?;

    let rule_set_version =
        store::postgres::replace_rule_set(&state.pool, &auth.app_id, &event, &rules).await?;

    Ok(Json(RuleSetWriteResponse {
        event,
        rule_set_version,
        rules: rules.len(),
    }))
}

/// `GET /v1/routing-rules/{event}`
pub async fn get_rules(
    State(state): State<AppState>,
    AdminAuth(auth): AdminAuth,
    Path(event): Path<String>,
) -> Result<Json<RuleSetResponse>, ApiError> {
    let rules = store::postgres::get_active_rules(&state.pool, &auth.app_id, &event).await?;

    let Some(first) = rules.first() else {
        return Err(ApiError::not_found(
            "rules_not_found",
            format!("event '{event}' has no active rule set"),
        ));
    };

    Ok(Json(RuleSetResponse {
        event,
        rule_set_version: first.rule_set_version,
        rules: rules.into_iter().map(RuleView::from).collect(),
    }))
}

fn map_rule_set_error(error: RuleSetError) -> ApiError {
    match error {
        RuleSetError::DuplicatePriority(priority) => ApiError::conflict(
            "duplicate_priority",
            format!("priority {priority} appears more than once"),
        ),
        RuleSetError::Invalid(problems) => {
            ApiError::unprocessable("invalid_rule_set", problems.join("; "))
        }
    }
}

/// Path identifiers are part of URLs and of configuration references, so keep
/// them to a predictable ASCII set.
fn validate_identifier(value: &str, field: &str) -> Result<(), ApiError> {
    let valid = !value.is_empty()
        && value.len() <= 120
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'));

    if valid {
        Ok(())
    } else {
        Err(ApiError::unprocessable(
            "invalid_identifier",
            format!("{field} must be 1-120 characters of ASCII letters, digits, '_', '-', or '.'"),
        ))
    }
}

fn default_true() -> bool {
    true
}
