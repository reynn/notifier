-- Initial schema for the notifier service.
-- One notification fans out to one delivery per resolved routing action.

CREATE TABLE notifications (
  id uuid PRIMARY KEY,
  app_id text NOT NULL,
  idempotency_key text,
  request_hash text NOT NULL,
  event text NOT NULL,
  template_name text NOT NULL,
  template_version integer NOT NULL,
  recipient jsonb,
  data jsonb NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX notifications_idem
  ON notifications(app_id, idempotency_key)
  WHERE idempotency_key IS NOT NULL;

CREATE INDEX notifications_app_created
  ON notifications(app_id, created_at DESC);

CREATE TABLE templates (
  id uuid PRIMARY KEY,
  app_id text NOT NULL,
  name text NOT NULL,
  version integer NOT NULL,
  subject text,
  default_body text NOT NULL,
  channel_bodies jsonb NOT NULL DEFAULT '{}'::jsonb,
  is_current boolean NOT NULL DEFAULT true,
  created_at timestamptz NOT NULL DEFAULT now(),
  UNIQUE (app_id, name, version)
);

CREATE UNIQUE INDEX templates_current
  ON templates(app_id, name)
  WHERE is_current;

CREATE TABLE routing_rules (
  id uuid PRIMARY KEY,
  app_id text NOT NULL,
  event text NOT NULL,
  rule_set_version integer NOT NULL,
  priority integer NOT NULL,
  match jsonb NOT NULL DEFAULT '{}'::jsonb,
  actions jsonb NOT NULL,
  enabled boolean NOT NULL DEFAULT true,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now(),
  UNIQUE (app_id, event, rule_set_version, priority)
);

CREATE UNIQUE INDEX routing_rules_active_priority
  ON routing_rules(app_id, event, priority)
  WHERE enabled;

CREATE INDEX routing_rules_lookup
  ON routing_rules(app_id, event, priority)
  WHERE enabled;

CREATE TABLE deliveries (
  id uuid PRIMARY KEY,
  notification_id uuid NOT NULL REFERENCES notifications(id) ON DELETE CASCADE,
  app_id text NOT NULL,
  routing_rule_id uuid REFERENCES routing_rules(id),
  channel text NOT NULL,
  endpoint_id text NOT NULL,
  recipient text,
  status text NOT NULL CHECK (status IN ('queued', 'sending', 'delivered', 'dead')),
  attempt_count integer NOT NULL DEFAULT 0,
  next_attempt_at timestamptz NOT NULL DEFAULT now(),
  locked_by text,
  locked_at timestamptz,
  lease_expires_at timestamptz,
  last_error text,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX deliveries_due
  ON deliveries(status, next_attempt_at);

CREATE INDEX deliveries_notification
  ON deliveries(notification_id);

CREATE TABLE delivery_attempts (
  id uuid PRIMARY KEY,
  delivery_id uuid NOT NULL REFERENCES deliveries(id) ON DELETE CASCADE,
  attempt_no integer NOT NULL,
  started_at timestamptz NOT NULL,
  finished_at timestamptz,
  outcome text NOT NULL,
  provider_ref text,
  error_code text,
  error_message text
);

CREATE INDEX delivery_attempts_delivery
  ON delivery_attempts(delivery_id, attempt_no);
