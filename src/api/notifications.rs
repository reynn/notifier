//! Public intake and delivery-status API.
//!
//! Intake resolves the first matching rule, pins the current template version,
//! and inserts the notification plus one queued delivery per target in one
//! transaction. The caller never chooses an app, channel, or endpoint.

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    api::{ApiJson, AppState, validate_identifier},
    auth::NotifyAuth,
    domain::{Delivery, DeliveryStatus, Notification, Recipient},
    error::ApiError,
    metrics::RouteOutcome,
    routing::{self, ResolveError},
    store::postgres::{self, InsertOutcome, NewDelivery, NewNotification},
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateNotificationRequest {
    pub event: String,
    pub data: Value,
    #[serde(default)]
    pub recipient: Option<Recipient>,
}

#[derive(Debug, Serialize)]
pub struct TemplateRef {
    pub name: String,
    pub version: i32,
}

#[derive(Debug, Serialize)]
pub struct DeliveryView {
    pub id: Uuid,
    pub channel: crate::domain::Channel,
    pub endpoint: String,
    pub status: DeliveryStatus,
    pub attempt_count: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl From<Delivery> for DeliveryView {
    fn from(delivery: Delivery) -> Self {
        Self {
            id: delivery.id,
            channel: delivery.channel,
            endpoint: delivery.endpoint_id,
            status: delivery.status,
            attempt_count: delivery.attempt_count,
            last_error: delivery.last_error,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct NotificationResponse {
    pub id: Uuid,
    pub status: &'static str,
    pub template: TemplateRef,
    pub deliveries: Vec<DeliveryView>,
}

#[derive(Debug, Serialize)]
pub struct RetryResponse {
    pub id: Uuid,
    pub status: DeliveryStatus,
    pub attempt_count: i32,
    pub next_attempt_at: DateTime<Utc>,
}

/// `POST /v1/notifications`
pub async fn create(
    State(state): State<AppState>,
    NotifyAuth(auth): NotifyAuth,
    headers: HeaderMap,
    ApiJson(body): ApiJson<CreateNotificationRequest>,
) -> Result<(StatusCode, Json<NotificationResponse>), ApiError> {
    validate_identifier(&body.event, "event")?;

    if !body.data.is_object() {
        return Err(ApiError::unprocessable(
            "invalid_request",
            "data must be a JSON object",
        ));
    }
    if let Some(recipient) = &body.recipient
        && !recipient.attributes.is_object()
    {
        return Err(ApiError::unprocessable(
            "invalid_request",
            "recipient.attributes must be a JSON object",
        ));
    }

    let idempotency_key = idempotency_key(&headers)?;
    let request_hash = request_hash(&body);

    // A replay must return the stored state even if templates or rules have
    // changed since the original request.
    if let Some(key) = &idempotency_key
        && let Some(existing) =
            postgres::find_notification_by_idempotency_key(&state.pool, &auth.app_id, key).await?
    {
        if existing.request_hash != request_hash {
            return Err(ApiError::conflict(
                "idempotency_conflict",
                "Idempotency-Key was reused with a different request body",
            ));
        }
        let response = load_notification_response(&state.pool, &auth.app_id, existing.id).await?;
        state.metrics.notification_replayed(&auth.app_id);
        return Ok((StatusCode::OK, Json(response)));
    }

    let context = routing::routing_context(&body.event, body.recipient.as_ref());
    let rule =
        postgres::find_matching_rule(&state.pool, &auth.app_id, &body.event, &context).await?;
    let Some(rule) = rule else {
        state.metrics.route_resolution(RouteOutcome::NoRoute);
        return Err(ApiError::unprocessable(
            "no_route",
            format!("no routing rule matched event '{}'", body.event),
        ));
    };
    state.metrics.route_resolution(RouteOutcome::Matched);

    let targets = match routing::resolve_action_targets(
        &state.config.endpoints,
        &auth.app_id,
        &rule.actions,
        body.recipient.as_ref(),
    ) {
        Ok(targets) => targets,
        Err(errors) => {
            state.metrics.route_resolution(RouteOutcome::InvalidActions);
            return Err(map_resolve_errors(errors));
        }
    };

    let template = postgres::get_current_template(&state.pool, &auth.app_id, &body.event)
        .await?
        .ok_or_else(|| {
            ApiError::unprocessable(
                "unknown_template",
                format!("event '{}' has no active template", body.event),
            )
        })?;

    let notification_id = Uuid::now_v7();
    let new_notification = NewNotification {
        id: notification_id,
        app_id: auth.app_id.clone(),
        idempotency_key,
        request_hash,
        event: body.event.clone(),
        template_name: template.name.clone(),
        template_version: template.version,
        recipient: body
            .recipient
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|err| ApiError::Internal(err.into()))?,
        data: body.data.clone(),
    };

    let new_deliveries: Vec<NewDelivery> = targets
        .into_iter()
        .map(|target| NewDelivery {
            id: Uuid::now_v7(),
            routing_rule_id: Some(rule.id),
            channel: target.channel,
            endpoint_id: target.endpoint_id,
            recipient: target.recipient,
        })
        .collect();

    let outcome = postgres::insert_notification_with_deliveries(
        &state.pool,
        &new_notification,
        &new_deliveries,
    )
    .await?;

    let (status, id) = match outcome {
        InsertOutcome::Inserted(id) => {
            state.metrics.notification_accepted(&auth.app_id);
            (StatusCode::ACCEPTED, id)
        }
        InsertOutcome::Replay(existing) => {
            if existing.request_hash != new_notification.request_hash {
                return Err(ApiError::conflict(
                    "idempotency_conflict",
                    "Idempotency-Key was reused with a different request body",
                ));
            }
            state.metrics.notification_replayed(&auth.app_id);
            (StatusCode::OK, existing.id)
        }
    };

    let response = load_notification_response(&state.pool, &auth.app_id, id).await?;
    Ok((status, Json(response)))
}

/// `GET /v1/notifications/{id}`
pub async fn get(
    State(state): State<AppState>,
    NotifyAuth(auth): NotifyAuth,
    Path(id): Path<String>,
) -> Result<Json<NotificationResponse>, ApiError> {
    let id = parse_id(&id, "notification_not_found")?;
    let response = load_notification_response(&state.pool, &auth.app_id, id).await?;
    Ok(Json(response))
}

/// `POST /v1/deliveries/{id}/retry`
pub async fn retry_delivery(
    State(state): State<AppState>,
    NotifyAuth(auth): NotifyAuth,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<RetryResponse>), ApiError> {
    let id = parse_id(&id, "delivery_not_found")?;

    let delivery = postgres::get_delivery(&state.pool, &auth.app_id, id)
        .await?
        .ok_or_else(|| ApiError::not_found("delivery_not_found", "delivery not found"))?;

    if delivery.status != DeliveryStatus::Dead {
        return Err(ApiError::conflict(
            "delivery_not_dead",
            format!(
                "delivery is {} and cannot be retried; only dead deliveries can be requeued",
                delivery.status.as_str()
            ),
        ));
    }

    let updated = postgres::requeue_delivery(&state.pool, &auth.app_id, id)
        .await?
        .ok_or_else(|| {
            ApiError::conflict(
                "delivery_not_dead",
                "delivery state changed before it could be requeued",
            )
        })?;

    Ok((
        StatusCode::ACCEPTED,
        Json(RetryResponse {
            id: updated.id,
            status: updated.status,
            attempt_count: updated.attempt_count,
            next_attempt_at: updated.next_attempt_at,
        }),
    ))
}

async fn load_notification_response(
    pool: &sqlx::PgPool,
    app_id: &str,
    id: Uuid,
) -> Result<NotificationResponse, ApiError> {
    let notification = postgres::get_notification(pool, app_id, id)
        .await?
        .ok_or_else(|| ApiError::not_found("notification_not_found", "notification not found"))?;
    let deliveries = postgres::get_deliveries(pool, app_id, id).await?;
    Ok(build_response(notification, deliveries))
}

fn build_response(notification: Notification, deliveries: Vec<Delivery>) -> NotificationResponse {
    let status = aggregate_status(&deliveries);
    NotificationResponse {
        id: notification.id,
        status,
        template: TemplateRef {
            name: notification.template_name,
            version: notification.template_version,
        },
        deliveries: deliveries.into_iter().map(DeliveryView::from).collect(),
    }
}

/// Aggregate status is derived, never stored: queued when nothing has started,
/// in_progress while any delivery is sending or mixed with queued work,
/// delivered/failed for uniform terminal states, and partially_delivered for a
/// mixed terminal set.
pub fn aggregate_status(deliveries: &[Delivery]) -> &'static str {
    if deliveries.is_empty() {
        return "queued";
    }

    if deliveries
        .iter()
        .all(|delivery| delivery.status == DeliveryStatus::Queued)
    {
        return "queued";
    }
    if deliveries
        .iter()
        .any(|delivery| delivery.status == DeliveryStatus::Sending)
    {
        return "in_progress";
    }
    if deliveries
        .iter()
        .all(|delivery| delivery.status == DeliveryStatus::Delivered)
    {
        return "delivered";
    }
    if deliveries
        .iter()
        .all(|delivery| delivery.status == DeliveryStatus::Dead)
    {
        return "failed";
    }
    if deliveries.iter().all(|delivery| {
        matches!(
            delivery.status,
            DeliveryStatus::Delivered | DeliveryStatus::Dead
        )
    }) {
        return "partially_delivered";
    }
    "in_progress"
}

fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let Some(value) = headers.get("idempotency-key") else {
        return Ok(None);
    };
    let key = value
        .to_str()
        .map_err(|_| {
            ApiError::bad_request(
                "invalid_idempotency_key",
                "Idempotency-Key must be valid ASCII",
            )
        })?
        .trim();

    if key.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_idempotency_key",
            "Idempotency-Key must not be empty",
        ));
    }
    if key.len() > 255 {
        return Err(ApiError::bad_request(
            "invalid_idempotency_key",
            "Idempotency-Key must be at most 255 bytes",
        ));
    }

    Ok(Some(key.to_string()))
}

#[derive(Serialize)]
struct RequestEnvelope<'a> {
    event: &'a str,
    data: &'a Value,
    recipient: Option<&'a Recipient>,
}

/// SHA-256 over the parsed envelope. serde_json maps are ordered, so
/// whitespace-only or key-order-only differences replay instead of conflicting.
fn request_hash(body: &CreateNotificationRequest) -> String {
    let envelope = RequestEnvelope {
        event: &body.event,
        data: &body.data,
        recipient: body.recipient.as_ref(),
    };
    let bytes = serde_json::to_vec(&envelope).expect("envelope is serializable");
    let digest = Sha256::digest(bytes);
    let mut hash = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(hash, "{byte:02x}");
    }
    hash
}

fn map_resolve_errors(errors: Vec<ResolveError>) -> ApiError {
    let messages = errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");

    if errors
        .iter()
        .any(|error| matches!(error, ResolveError::MissingRecipient(_)))
    {
        return ApiError::unprocessable("recipient_attribute_missing", messages);
    }
    if errors
        .iter()
        .any(|error| matches!(error, ResolveError::InvalidRecipient { .. }))
    {
        return ApiError::unprocessable("invalid_recipient", messages);
    }
    ApiError::unprocessable("invalid_route", messages)
}

fn parse_id(value: &str, code: &'static str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(value).map_err(|_| ApiError::not_found(code, "resource not found"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Channel;

    fn delivery(status: DeliveryStatus) -> Delivery {
        Delivery {
            id: Uuid::now_v7(),
            notification_id: Uuid::now_v7(),
            app_id: "default".to_string(),
            routing_rule_id: None,
            channel: Channel::Webhook,
            endpoint_id: "hook".to_string(),
            recipient: None,
            status,
            attempt_count: 0,
            next_attempt_at: Utc::now(),
            last_error: None,
        }
    }

    #[test]
    fn aggregate_status_covers_all_shapes() {
        use DeliveryStatus::*;

        assert_eq!(aggregate_status(&[delivery(Queued)]), "queued");
        assert_eq!(
            aggregate_status(&[delivery(Queued), delivery(Queued)]),
            "queued"
        );
        assert_eq!(
            aggregate_status(&[delivery(Sending), delivery(Queued)]),
            "in_progress"
        );
        assert_eq!(
            aggregate_status(&[delivery(Delivered), delivery(Delivered)]),
            "delivered"
        );
        assert_eq!(
            aggregate_status(&[delivery(Dead), delivery(Dead)]),
            "failed"
        );
        assert_eq!(
            aggregate_status(&[delivery(Delivered), delivery(Dead)]),
            "partially_delivered"
        );
        assert_eq!(
            aggregate_status(&[delivery(Delivered), delivery(Queued)]),
            "in_progress"
        );
    }

    #[test]
    fn request_hash_ignores_json_formatting_only() {
        let a: CreateNotificationRequest = serde_json::from_value(serde_json::json!({
            "event": "build_failed",
            "data": {"repo": "notifier", "run_url": "https://ci.example.com/42"}
        }))
        .unwrap();
        let b: CreateNotificationRequest = serde_json::from_str(
            r#"{ "data": { "run_url": "https://ci.example.com/42", "repo": "notifier" },
                 "event": "build_failed" }"#,
        )
        .unwrap();
        assert_eq!(request_hash(&a), request_hash(&b));

        let c: CreateNotificationRequest = serde_json::from_value(serde_json::json!({
            "event": "build_failed",
            "data": {"repo": "other"}
        }))
        .unwrap();
        assert_ne!(request_hash(&a), request_hash(&c));
    }
}
