//! Rule-set validation.
//!
//! Validation runs when an admin replaces a rule set and again when intake
//! resolves one, because endpoint configuration can change between the two.

use std::collections::HashSet;
use std::fmt;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    config::{ChannelKind, EndpointConfig},
    domain::{Action, Channel, Recipient},
};

/// Recipient paths a rule action may resolve at intake.
pub const ALLOWED_RECIPIENT_PATHS: [&str; 3] =
    ["recipient.email", "recipient.phone", "recipient.discord_id"];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleInput {
    pub priority: i32,
    #[serde(default = "default_match", rename = "match")]
    pub match_value: Value,
    pub actions: Vec<Action>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct NewRule {
    pub priority: i32,
    pub match_value: Value,
    pub actions: Vec<Action>,
    pub enabled: bool,
}

#[derive(Debug)]
pub enum RuleSetError {
    /// Two rules share a priority. This is a conflict with the ordered set,
    /// not a malformed field.
    DuplicatePriority(i32),
    /// One or more rules are not usable. All problems are reported together.
    Invalid(Vec<String>),
}

impl fmt::Display for RuleSetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicatePriority(priority) => {
                write!(f, "priority {priority} appears more than once")
            }
            Self::Invalid(problems) => write!(f, "{}", problems.join("; ")),
        }
    }
}

impl std::error::Error for RuleSetError {}

/// Validates a complete replacement set for one event and app.
///
/// Checks endpoint existence, app and channel agreement, recipient paths,
/// action count, and the presence of an enabled catch-all. Endpoints are the
/// deployment-owned allowlist; rules can only reference them.
pub fn validate_rule_set(
    endpoints: &[EndpointConfig],
    app_id: &str,
    rules: &[RuleInput],
    max_actions_per_rule: usize,
) -> Result<Vec<NewRule>, RuleSetError> {
    if rules.is_empty() {
        return Err(RuleSetError::Invalid(vec![
            "rule set must contain at least one rule".to_string(),
        ]));
    }

    let mut priorities = HashSet::new();
    for rule in rules {
        if !priorities.insert(rule.priority) {
            return Err(RuleSetError::DuplicatePriority(rule.priority));
        }
    }

    let mut problems = Vec::new();
    let mut has_catch_all = false;

    for rule in rules {
        let prefix = format!("rule {}", rule.priority);

        if rule.priority < 0 {
            problems.push(format!("{prefix}: priority must not be negative"));
        }
        if !rule.match_value.is_object() {
            problems.push(format!("{prefix}: match must be a JSON object"));
        }
        if rule.enabled
            && rule
                .match_value
                .as_object()
                .map(|object| object.is_empty())
                .unwrap_or(false)
        {
            has_catch_all = true;
        }

        if rule.actions.is_empty() {
            problems.push(format!("{prefix}: at least one action is required"));
        }
        if rule.actions.len() > max_actions_per_rule {
            problems.push(format!(
                "{prefix}: at most {max_actions_per_rule} actions are allowed"
            ));
        }

        for (index, action) in rule.actions.iter().enumerate() {
            let action_label = format!("{prefix} action {index}");
            validate_action(endpoints, app_id, action, &action_label, &mut problems);
        }
    }

    if !has_catch_all {
        problems.push("rule set needs an enabled catch-all rule with match {}".to_string());
    }

    if problems.is_empty() {
        Ok(rules
            .iter()
            .map(|rule| NewRule {
                priority: rule.priority,
                match_value: rule.match_value.clone(),
                actions: rule.actions.clone(),
                enabled: rule.enabled,
            })
            .collect())
    } else {
        Err(RuleSetError::Invalid(problems))
    }
}

fn validate_action(
    endpoints: &[EndpointConfig],
    app_id: &str,
    action: &Action,
    label: &str,
    problems: &mut Vec<String>,
) {
    let endpoint = endpoints
        .iter()
        .find(|endpoint| endpoint.id == action.endpoint && endpoint.app_id == app_id);

    let endpoint = match endpoint {
        Some(endpoint) => endpoint,
        None => {
            problems.push(format!(
                "{label}: unknown endpoint '{}' for app '{app_id}'",
                action.endpoint
            ));
            return;
        }
    };

    let endpoint_channel = match endpoint.channel {
        ChannelKind::Discord => Channel::Discord,
        ChannelKind::Email => Channel::Email,
        ChannelKind::Sms => Channel::Sms,
        ChannelKind::Webhook => Channel::Webhook,
    };

    if endpoint_channel != action.channel {
        problems.push(format!(
            "{label}: endpoint '{}' is {} but the action channel is {}",
            action.endpoint, endpoint_channel, action.channel
        ));
        return;
    }

    match action.channel {
        Channel::Discord | Channel::Webhook => {
            if action.to.is_some() {
                problems.push(format!(
                    "{label}: {} actions must omit recipient path 'to'",
                    action.channel
                ));
            }
        }
        Channel::Email => {
            if action.to.as_deref() != Some("recipient.email") {
                problems.push(format!(
                    "{label}: email actions must use 'to': 'recipient.email'"
                ));
            }
        }
        Channel::Sms => {
            if action.to.as_deref() != Some("recipient.phone") {
                problems.push(format!(
                    "{label}: sms actions must use 'to': 'recipient.phone'"
                ));
            }
        }
    }

    if let Some(path) = action.to.as_deref()
        && !ALLOWED_RECIPIENT_PATHS.contains(&path)
    {
        problems.push(format!(
            "{label}: '{path}' is not an allowed recipient path"
        ));
    }
}

/// A routing action resolved against the caller's recipient context.
#[derive(Debug, Clone)]
pub struct ResolvedTarget {
    pub channel: Channel,
    pub endpoint_id: String,
    pub recipient: Option<String>,
}

#[derive(Debug)]
pub enum ResolveError {
    /// The action needs a recipient path the caller did not supply, or supplied
    /// empty.
    MissingRecipient(String),
    /// The path resolved, but the value is not valid for the channel.
    InvalidRecipient { path: String, message: String },
    /// The endpoint is missing, belongs to another app, has the wrong channel,
    /// or the action shape is invalid.
    InvalidAction(String),
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingRecipient(path) => write!(f, "recipient attribute '{path}' is required"),
            Self::InvalidRecipient { path, message } => write!(f, "'{path}' {message}"),
            Self::InvalidAction(message) => f.write_str(message),
        }
    }
}

/// Builds the object that JSONB rules are matched against. The empty match
/// rule is contained by every context, which is why it acts as the catch-all.
pub fn routing_context(event: &str, recipient: Option<&Recipient>) -> Value {
    let mut context = serde_json::Map::new();
    context.insert("event".to_string(), Value::String(event.to_string()));
    if let Some(recipient) = recipient {
        context.insert(
            "recipient".to_string(),
            serde_json::to_value(recipient).unwrap_or_else(|_| json!({})),
        );
    }
    Value::Object(context)
}

/// Validates and resolves every action in a matched rule.
///
/// Configuration can change between the admin write and intake, so endpoint
/// existence, app ownership, channel agreement, and recipient paths are all
/// checked again here.
pub fn resolve_action_targets(
    endpoints: &[EndpointConfig],
    app_id: &str,
    actions: &[Action],
    recipient: Option<&Recipient>,
) -> Result<Vec<ResolvedTarget>, Vec<ResolveError>> {
    let mut targets = Vec::with_capacity(actions.len());
    let mut errors = Vec::new();

    for action in actions {
        match resolve_one(endpoints, app_id, action, recipient) {
            Ok(target) => targets.push(target),
            Err(error) => errors.push(error),
        }
    }

    if errors.is_empty() {
        Ok(targets)
    } else {
        Err(errors)
    }
}

fn resolve_one(
    endpoints: &[EndpointConfig],
    app_id: &str,
    action: &Action,
    recipient: Option<&Recipient>,
) -> Result<ResolvedTarget, ResolveError> {
    let endpoint = endpoints
        .iter()
        .find(|endpoint| endpoint.id == action.endpoint && endpoint.app_id == app_id)
        .ok_or_else(|| {
            ResolveError::InvalidAction(format!(
                "endpoint '{}' is not configured for this app",
                action.endpoint
            ))
        })?;

    let endpoint_channel = match endpoint.channel {
        ChannelKind::Discord => Channel::Discord,
        ChannelKind::Email => Channel::Email,
        ChannelKind::Sms => Channel::Sms,
        ChannelKind::Webhook => Channel::Webhook,
    };

    if endpoint_channel != action.channel {
        return Err(ResolveError::InvalidAction(format!(
            "endpoint '{}' is {} but the action channel is {}",
            action.endpoint, endpoint_channel, action.channel
        )));
    }

    let recipient_value = match action.channel {
        Channel::Discord | Channel::Webhook => {
            if action.to.is_some() {
                return Err(ResolveError::InvalidAction(format!(
                    "{} actions must omit 'to'",
                    action.channel
                )));
            }
            None
        }
        Channel::Email | Channel::Sms => {
            let expected = match action.channel {
                Channel::Email => "recipient.email",
                _ => "recipient.phone",
            };
            let path = action.to.as_deref().ok_or_else(|| {
                ResolveError::InvalidAction(format!(
                    "{} actions must set 'to' to '{expected}'",
                    action.channel
                ))
            })?;

            if path != expected {
                return Err(ResolveError::InvalidAction(format!(
                    "{} actions must use '{expected}', not '{path}'",
                    action.channel
                )));
            }

            let value = recipient_value(recipient, path)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| ResolveError::MissingRecipient(path.to_string()))?;

            match action.channel {
                Channel::Email if !is_email(value) => {
                    return Err(ResolveError::InvalidRecipient {
                        path: path.to_string(),
                        message: "is not a valid email address".to_string(),
                    });
                }
                Channel::Sms if !is_e164(value) => {
                    return Err(ResolveError::InvalidRecipient {
                        path: path.to_string(),
                        message: "is not an E.164 phone number".to_string(),
                    });
                }
                _ => {}
            }

            Some(value.to_string())
        }
    };

    Ok(ResolvedTarget {
        channel: action.channel,
        endpoint_id: action.endpoint.clone(),
        recipient: recipient_value,
    })
}

fn recipient_value<'a>(recipient: Option<&'a Recipient>, path: &str) -> Option<&'a str> {
    let recipient = recipient?;
    match path {
        "recipient.email" => recipient.email.as_deref(),
        "recipient.phone" => recipient.phone.as_deref(),
        "recipient.discord_id" => recipient.discord_id.as_deref(),
        _ => None,
    }
}

/// Lightweight shape check; deliverability is the provider's concern.
pub fn is_email(value: &str) -> bool {
    let mut parts = value.split('@');
    let local = parts.next().unwrap_or_default();
    let domain = parts.next().unwrap_or_default();
    !local.is_empty()
        && !domain.is_empty()
        && parts.next().is_none()
        && !value.chars().any(char::is_whitespace)
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
}

/// E.164: a leading plus, a non-zero country digit, then 7-15 digits total.
pub fn is_e164(value: &str) -> bool {
    let Some(digits) = value.strip_prefix('+') else {
        return false;
    };
    (7..=15).contains(&digits.len())
        && digits.chars().all(|ch| ch.is_ascii_digit())
        && !digits.starts_with('0')
}

fn default_true() -> bool {
    true
}

fn default_match() -> Value {
    json!({})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EndpointConfig;

    fn endpoints() -> Vec<EndpointConfig> {
        vec![
            endpoint("ops-alerts", "default", ChannelKind::Discord),
            endpoint("crm-sync", "default", ChannelKind::Webhook),
            endpoint("smtp-default", "default", ChannelKind::Email),
            endpoint("twilio-default", "default", ChannelKind::Sms),
            endpoint("other-app", "other", ChannelKind::Discord),
        ]
    }

    fn endpoint(id: &str, app: &str, channel: ChannelKind) -> EndpointConfig {
        EndpointConfig {
            id: id.to_string(),
            app_id: app.to_string(),
            channel,
            webhook_url_env: Some("URL".to_string()),
            from: Some("from@example.com".to_string()),
            smtp_url_env: Some("SMTP".to_string()),
            account_sid_env: Some("SID".to_string()),
            auth_token_env: Some("TOKEN".to_string()),
            url: Some("https://example.com/hook".to_string()),
            signing_secret_env: Some("SECRET".to_string()),
        }
    }

    fn rule(priority: i32, match_value: Value, actions: Vec<Action>) -> RuleInput {
        RuleInput {
            priority,
            match_value,
            actions,
            enabled: true,
        }
    }

    fn discord(endpoint: &str) -> Action {
        Action {
            channel: Channel::Discord,
            endpoint: endpoint.to_string(),
            to: None,
        }
    }

    fn email(endpoint: &str) -> Action {
        Action {
            channel: Channel::Email,
            endpoint: endpoint.to_string(),
            to: Some("recipient.email".to_string()),
        }
    }

    #[test]
    fn accepts_the_seed_shaped_rule_set() {
        let rules = vec![
            rule(
                10,
                json!({"recipient": {"attributes": {"tier": "oncall"}}}),
                vec![discord("ops-alerts"), email("smtp-default")],
            ),
            rule(100, json!({}), vec![discord("ops-alerts")]),
        ];
        let validated = validate_rule_set(&endpoints(), "default", &rules, 20).unwrap();
        assert_eq!(validated.len(), 2);
        assert_eq!(validated[0].priority, 10);
    }

    #[test]
    fn rejects_duplicate_priorities() {
        let rules = vec![
            rule(10, json!({}), vec![discord("ops-alerts")]),
            rule(10, json!({}), vec![discord("ops-alerts")]),
        ];
        assert!(matches!(
            validate_rule_set(&endpoints(), "default", &rules, 20),
            Err(RuleSetError::DuplicatePriority(10))
        ));
    }

    #[test]
    fn rejects_unknown_and_cross_app_endpoints() {
        let rules = vec![
            rule(10, json!({}), vec![discord("missing")]),
            rule(20, json!({}), vec![discord("other-app")]),
        ];
        let err = validate_rule_set(&endpoints(), "default", &rules, 20).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("unknown endpoint 'missing'"));
        assert!(message.contains("unknown endpoint 'other-app'"));
    }

    #[test]
    fn rejects_channel_mismatch_and_recipient_path_misuse() {
        let rules = vec![rule(
            10,
            json!({}),
            vec![
                Action {
                    channel: Channel::Email,
                    endpoint: "ops-alerts".to_string(),
                    to: Some("recipient.email".to_string()),
                },
                Action {
                    channel: Channel::Discord,
                    endpoint: "ops-alerts".to_string(),
                    to: Some("recipient.email".to_string()),
                },
                Action {
                    channel: Channel::Email,
                    endpoint: "smtp-default".to_string(),
                    to: Some("recipient.phone".to_string()),
                },
            ],
        )];
        let err = validate_rule_set(&endpoints(), "default", &rules, 20).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("is discord but the action channel is email"));
        assert!(message.contains("discord actions must omit"));
        assert!(message.contains("email actions must use"));
    }

    #[test]
    fn requires_an_enabled_catch_all() {
        let rules = vec![
            rule(
                10,
                json!({"recipient": {"id": "a"}}),
                vec![discord("ops-alerts")],
            ),
            rule(
                20,
                json!({"recipient": {"id": "b"}}),
                vec![discord("ops-alerts")],
            ),
        ];
        let err = validate_rule_set(&endpoints(), "default", &rules, 20).unwrap_err();
        assert!(err.to_string().contains("catch-all"));

        let mut catch_all = rule(30, json!({}), vec![discord("ops-alerts")]);
        catch_all.enabled = false;
        let rules = vec![
            rule(
                10,
                json!({"recipient": {"id": "a"}}),
                vec![discord("ops-alerts")],
            ),
            catch_all,
        ];
        let err = validate_rule_set(&endpoints(), "default", &rules, 20).unwrap_err();
        assert!(err.to_string().contains("catch-all"));
    }

    #[test]
    fn enforces_the_action_cap() {
        let rules = vec![rule(
            10,
            json!({}),
            vec![discord("ops-alerts"), email("smtp-default")],
        )];
        let err = validate_rule_set(&endpoints(), "default", &rules, 1).unwrap_err();
        assert!(err.to_string().contains("at most 1 actions are allowed"));
    }

    fn sms(endpoint: &str) -> Action {
        Action {
            channel: Channel::Sms,
            endpoint: endpoint.to_string(),
            to: Some("recipient.phone".to_string()),
        }
    }

    fn recipient() -> Recipient {
        Recipient {
            id: Some("oncall".to_string()),
            email: Some("oncall@example.com".to_string()),
            phone: Some("+15551234567".to_string()),
            discord_id: None,
            attributes: json!({"tier": "oncall"}),
        }
    }

    #[test]
    fn resolves_actions_to_channel_targets() {
        let actions = vec![
            discord("ops-alerts"),
            email("smtp-default"),
            sms("twilio-default"),
        ];
        let targets =
            resolve_action_targets(&endpoints(), "default", &actions, Some(&recipient())).unwrap();
        assert_eq!(targets.len(), 3);
        assert_eq!(targets[0].recipient, None);
        assert_eq!(targets[1].recipient.as_deref(), Some("oncall@example.com"));
        assert_eq!(targets[2].recipient.as_deref(), Some("+15551234567"));
    }

    #[test]
    fn missing_and_invalid_recipients_are_distinct() {
        let mut missing = recipient();
        missing.email = None;
        let err = resolve_action_targets(
            &endpoints(),
            "default",
            &[email("smtp-default")],
            Some(&missing),
        )
        .unwrap_err();
        assert!(matches!(err[0], ResolveError::MissingRecipient(_)));

        let mut invalid = recipient();
        invalid.email = Some("not-an-email".to_string());
        let err = resolve_action_targets(
            &endpoints(),
            "default",
            &[email("smtp-default")],
            Some(&invalid),
        )
        .unwrap_err();
        assert!(matches!(err[0], ResolveError::InvalidRecipient { .. }));

        let err = resolve_action_targets(&endpoints(), "default", &[email("smtp-default")], None)
            .unwrap_err();
        assert!(matches!(err[0], ResolveError::MissingRecipient(_)));
    }

    #[test]
    fn rejects_actions_whose_endpoint_changed() {
        let actions = vec![Action {
            channel: Channel::Email,
            endpoint: "ops-alerts".to_string(),
            to: Some("recipient.email".to_string()),
        }];
        let err = resolve_action_targets(&endpoints(), "default", &actions, Some(&recipient()))
            .unwrap_err();
        assert!(matches!(err[0], ResolveError::InvalidAction(_)));

        let err = resolve_action_targets(&endpoints(), "default", &[discord("other-app")], None)
            .unwrap_err();
        assert!(matches!(err[0], ResolveError::InvalidAction(_)));
    }

    #[test]
    fn routing_context_omits_absent_recipient() {
        let context = routing_context("build_failed", None);
        assert_eq!(context, json!({"event": "build_failed"}));

        let context = routing_context("build_failed", Some(&recipient()));
        assert_eq!(context["recipient"]["email"], "oncall@example.com");
        assert_eq!(context["recipient"]["attributes"]["tier"], "oncall");
    }

    #[test]
    fn recipient_shape_helpers() {
        assert!(is_email("a@b.co"));
        assert!(!is_email("a@b"));
        assert!(!is_email("a b@c.co"));
        assert!(!is_email("@b.co"));
        assert!(is_e164("+15551234567"));
        assert!(!is_e164("5551234567"));
        assert!(!is_e164("+0555123456"));
        assert!(!is_e164("+123"));
    }
}
