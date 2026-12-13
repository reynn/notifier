//! Template validation and rendering.
//!
//! Templates are immutable database rows. The admin API compiles every body
//! before saving; the worker renders the pinned version at send time with
//! strict-undefined semantics.

use std::collections::BTreeMap;
use std::fmt;

use minijinja::{Environment, UndefinedBehavior, value::Value as MiniValue};
use serde_json::Value;

use crate::domain::{Channel, TemplateVersion};

#[derive(Debug, Clone)]
pub struct NewTemplate {
    pub name: String,
    pub subject: Option<String>,
    pub default_body: String,
    pub channel_bodies: BTreeMap<Channel, String>,
    pub activate: bool,
}

#[derive(Debug)]
pub enum TemplateError {
    EmptyBody { field: String },
    UnknownChannel(String),
    Syntax { field: String, message: String },
    Render { field: String, message: String },
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyBody { field } => write!(f, "{field} must not be empty"),
            Self::UnknownChannel(channel) => write!(f, "unknown channel key: {channel}"),
            Self::Syntax { field, message } => write!(f, "{field}: {message}"),
            Self::Render { field, message } => write!(f, "{field}: {message}"),
        }
    }
}

impl std::error::Error for TemplateError {}

/// Compiles every body and the optional subject. Compilation does not require
/// data, so this is safe to run before the template is stored.
pub fn validate(template: &NewTemplate) -> Result<(), TemplateError> {
    if template.default_body.trim().is_empty() {
        return Err(TemplateError::EmptyBody {
            field: "default_body".to_string(),
        });
    }
    compile("default_body", &template.default_body)?;

    if let Some(subject) = &template.subject {
        if subject.trim().is_empty() {
            return Err(TemplateError::EmptyBody {
                field: "subject".to_string(),
            });
        }
        compile("subject", subject)?;
    }

    for (channel, body) in &template.channel_bodies {
        if body.trim().is_empty() {
            return Err(TemplateError::EmptyBody {
                field: format!("channel_bodies.{channel}"),
            });
        }
        compile(&format!("channel_bodies.{channel}"), body)?;
    }

    Ok(())
}

/// Compiles one template body. `field` is used in error messages.
pub fn compile(field: &str, source: &str) -> Result<(), TemplateError> {
    build_env(field, source).map(|_| ())
}

fn build_env(field: &str, source: &str) -> Result<Environment<'static>, TemplateError> {
    let mut env = Environment::new();
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    env.add_template_owned("body", source.to_string())
        .map_err(|err| TemplateError::Syntax {
            field: field.to_string(),
            message: err.to_string(),
        })?;
    Ok(env)
}

/// A pinned template version compiled once. The worker caches these by
/// `(app_id, name, version)`; rendering never looks at `is_current`.
#[derive(Clone)]
pub struct CompiledTemplate {
    subject: Option<Environment<'static>>,
    default_body: Environment<'static>,
    channel_bodies: BTreeMap<Channel, Environment<'static>>,
}

impl CompiledTemplate {
    /// Compiles the pinned version. Syntax failures here mean the database row
    /// is unusable; the worker records a permanent delivery error.
    pub fn compile(template: &TemplateVersion) -> Result<Self, TemplateError> {
        let default_body = build_env("default_body", &template.default_body)?;

        let subject = match &template.subject {
            Some(source) => Some(build_env("subject", source)?),
            None => None,
        };

        let mut channel_bodies = BTreeMap::new();
        for (channel, source) in &template.channel_bodies {
            channel_bodies.insert(
                *channel,
                build_env(&format!("channel_bodies.{channel}"), source)?,
            );
        }

        Ok(Self {
            subject,
            default_body,
            channel_bodies,
        })
    }

    /// Renders the channel body (or the default) with strict undefined
    /// semantics. Only email renders a subject.
    pub fn render(&self, channel: Channel, data: &Value) -> Result<Rendered, TemplateError> {
        let context = MiniValue::from_serialize(serde_json::json!({ "data": data }));
        let body_env = self
            .channel_bodies
            .get(&channel)
            .unwrap_or(&self.default_body);

        let body = render_in(body_env, "body", &context)?;
        let subject = match (&self.subject, channel) {
            (Some(env), Channel::Email) => Some(render_in(env, "subject", &context)?),
            _ => None,
        };

        Ok(Rendered { subject, body })
    }
}

#[derive(Debug, Clone)]
pub struct Rendered {
    pub subject: Option<String>,
    pub body: String,
}

/// Renders the pinned template for one channel. A channel body overrides the
/// default; a missing variable is a render error, not an empty string.
///
/// The worker uses [`CompiledTemplate`] directly so a pinned version is
/// compiled once; this convenience entry point remains for tests and callers
/// that render a single message.
pub fn render(
    template: &TemplateVersion,
    channel: Channel,
    data: &Value,
) -> Result<Rendered, TemplateError> {
    CompiledTemplate::compile(template)?.render(channel, data)
}

fn render_in(
    env: &Environment<'static>,
    field: &str,
    context: &MiniValue,
) -> Result<String, TemplateError> {
    let template = env
        .get_template("body")
        .map_err(|err| TemplateError::Render {
            field: field.to_string(),
            message: err.to_string(),
        })?;
    template
        .render(context)
        .map_err(|err| TemplateError::Render {
            field: field.to_string(),
            message: err.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use uuid::Uuid;

    fn template() -> TemplateVersion {
        TemplateVersion {
            id: Uuid::now_v7(),
            app_id: "default".to_string(),
            name: "build_failed".to_string(),
            version: 1,
            subject: Some("Build failed: {{ data.repo }}".to_string()),
            default_body: "Build {{ data.repo }} failed. {{ data.run_url }}".to_string(),
            channel_bodies: BTreeMap::from([(
                Channel::Discord,
                "**Build failed:** {{ data.repo }}".to_string(),
            )]),
            is_current: true,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn accepts_valid_templates() {
        let new = NewTemplate {
            name: "build_failed".to_string(),
            subject: Some("Build failed: {{ data.repo }}".to_string()),
            default_body: "Build {{ data.repo }} failed".to_string(),
            channel_bodies: BTreeMap::from([(
                Channel::Sms,
                "Build failed: {{ data.repo }}".to_string(),
            )]),
            activate: true,
        };
        validate(&new).unwrap();
    }

    #[test]
    fn rejects_syntax_errors_and_empty_bodies() {
        let bad_syntax = NewTemplate {
            name: "bad".to_string(),
            subject: None,
            default_body: "{{ data.repo ".to_string(),
            channel_bodies: BTreeMap::new(),
            activate: true,
        };
        assert!(matches!(
            validate(&bad_syntax),
            Err(TemplateError::Syntax { .. })
        ));

        let empty = NewTemplate {
            name: "empty".to_string(),
            subject: None,
            default_body: "   ".to_string(),
            channel_bodies: BTreeMap::new(),
            activate: true,
        };
        match validate(&empty) {
            Err(TemplateError::EmptyBody { field }) => assert_eq!(field, "default_body"),
            other => panic!("expected empty body error, got {other:?}"),
        }
    }

    #[test]
    fn render_prefers_channel_body_and_subject_only_for_email() {
        let data = serde_json::json!({
            "repo": "notifier",
            "run_url": "https://ci.example.com/runs/42"
        });
        let rendered = render(&template(), Channel::Discord, &data).unwrap();
        assert_eq!(rendered.body, "**Build failed:** notifier");
        assert!(rendered.subject.is_none());

        let rendered = render(&template(), Channel::Email, &data).unwrap();
        assert_eq!(
            rendered.body,
            "Build notifier failed. https://ci.example.com/runs/42"
        );
        assert_eq!(rendered.subject.as_deref(), Some("Build failed: notifier"));
    }

    #[test]
    fn missing_variables_fail_rendering() {
        let data = serde_json::json!({ "repo": "notifier" });
        let err = render(&template(), Channel::Email, &data).unwrap_err();
        assert!(matches!(err, TemplateError::Render { .. }));
    }
}
