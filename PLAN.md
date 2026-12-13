---
title: "Notifier Service"
brief: "A multi-app Rust notification service with Postgres-backed delivery, server-side routing rules, versioned database templates, and separate API and worker containers."
kind: "plan"
localOnly: true
---

# Notifier Service

The repository currently contains a Rust 2024 package (`Cargo.toml`), a hello-world `src/main.rs`, a README describing a notification middleman, and a deleted `go.mod` from the initial Go scaffold. There are no modules, routes, schema, or provider integrations yet. This plan defines the first real service slice.

The caller sends one logical event and the service decides where it goes. A caller says "this build failed for this recipient" and the notifier resolves the app's routing rules, snaps the current template version, creates one durable delivery per resolved target in Postgres, and lets a separate worker process render and send through Discord, SMTP email, Twilio SMS, or a signed webhook. The API and worker are independent binaries sharing one library and one database, so either side can be restarted or scaled without losing accepted work. Both ship in one container image, and a Compose stack runs Postgres, migrations, the API, and the worker locally.

<Callout id="settled-decisions" tone="decision">

The architecture is settled around four choices: **Postgres with a separate worker** for delivery, **server-side routing rules** for channel selection, **database-managed versioned templates**, and **multi-app rows plus scoped auth from day one**. The API never sends a provider request; the worker never accepts an inbound notification.

Packaging and operations are also settled: **one container image** used by the API, worker, and migrate binaries; a **local Compose stack**; a **per-replica in-process token bucket** keyed by app; **no automatic SMS fallback**; and a **checked-in seed migration** for initial templates and routing rules.

</Callout>

### Outcome

A caller sends an event name, template data, and an optional recipient profile. The API authenticates the app, validates the request, resolves the first matching routing rule, pins the current template version, and writes the notification plus every delivery in one Postgres transaction. It returns `202` immediately. The worker claims due deliveries with `FOR UPDATE SKIP LOCKED`, renders the pinned template version, calls the matching driver, records every attempt, and retries only failures that can succeed later. A status endpoint exposes the aggregate result and each channel's state.

<Checklist
  id="done-criteria"
  items={[
    { id: "split-processes", label: "The package builds a shared library plus separate API, worker, and migrate binaries" },
    { id: "containers", label: "One container image runs all three binaries; Compose starts Postgres, migrate, API, and worker" },
    { id: "postgres", label: "Postgres stores notifications, deliveries, attempts, routing rules, and versioned templates" },
    { id: "seed", label: "A checked-in seed migration provisions the initial template and routing rule set" },
    { id: "routing", label: "The API resolves the first matching app-scoped rule and creates one delivery per action" },
    { id: "templates", label: "Template updates create immutable versions; each notification pins the version used at intake" },
    { id: "tenancy", label: "Every row, query, admin change, and status read is scoped to an authenticated app with scopes" },
    { id: "worker", label: "Two worker processes can run concurrently without claiming the same delivery" },
    { id: "rate-limit", label: "Each API replica enforces a per-app token bucket and returns 429 with Retry-After on overflow" },
    { id: "retry", label: "Retryable failures back off; permanent failures and exhausted retries dead-letter with attempt history" },
    { id: "no-sms-fallback", label: "A permanently failed SMS dead-letters without automatically creating an email or secondary-SMS delivery" },
    { id: "verification", label: "An end-to-end test runs the real API and worker against Postgres and a local webhook sink" }
  ]}
/>

### One notification, end to end

A CI job reports a failed build for the on-call recipient. The caller supplies the event, the data used by templates, and the recipient profile that routing rules can inspect.

<Code
  id="request-example"
  filename="POST /v1/notifications"
  language="http"
  caption="The caller supplies a logical event and recipient context; it does not choose channels or provider URLs."
  code={`POST /v1/notifications HTTP/1.1
Authorization: Bearer ntfr_live_...
Idempotency-Key: build-12345
Content-Type: application/json

{
  "event": "build_failed",
  "data": {
    "repo": "notifier",
    "branch": "main",
    "run_url": "https://ci.example.com/runs/42"
  },
  "recipient": {
    "id": "oncall-primary",
    "email": "oncall@example.com",
    "phone": "+15551234567",
    "attributes": { "tier": "oncall" }
  }
}`}
/>

The app's routing rules decide that an on-call recipient gets Discord, webhook, email, and SMS, while everyone else gets only Discord and webhook. Rules are ordered; the first match wins.

```json
{
  "rules": [
    {
      "priority": 10,
      "match": { "recipient": { "attributes": { "tier": "oncall" } } },
      "actions": [
        { "channel": "discord", "endpoint": "ops-alerts" },
        { "channel": "webhook", "endpoint": "crm-sync" },
        { "channel": "email", "endpoint": "smtp-default", "to": "recipient.email" },
        { "channel": "sms", "endpoint": "twilio-default", "to": "recipient.phone" }
      ]
    },
    {
      "priority": 100,
      "match": {},
      "actions": [
        { "channel": "discord", "endpoint": "ops-alerts" },
        { "channel": "webhook", "endpoint": "crm-sync" }
      ]
    }
  ]
}
```

The template is stored in Postgres and edited through the admin API. Updating it creates a new immutable version; this notification pins the version that was current at intake.

```json
{
  "subject": "Build failed: {{ data.repo }} ({{ data.branch }})",
  "default_body": "Build {{ data.repo }} failed on {{ data.branch }}. Details: {{ data.run_url }}",
  "channel_bodies": {
    "discord": "**Build failed:** {{ data.repo }} on {{ data.branch }}\n{{ data.run_url }}",
    "sms": "Build failed: {{ data.repo }}. {{ data.run_url }}"
  },
  "activate": true
}
```

<Code
  id="response-example"
  filename="202 Accepted"
  language="json"
  caption="The response is immediate; routing is resolved and delivery state is durable before the response is written."
  code={`{
  "id": "0192f4c1-a8b2-7c31-9f4e-6a1d2b3c4d5e",
  "status": "queued",
  "template": { "name": "build_failed", "version": 7 },
  "deliveries": [
    { "id": "0192f4c1-b0a1-7d42-8e5f-7b2c3d4e5f60", "channel": "discord", "endpoint": "ops-alerts", "status": "queued" },
    { "id": "0192f4c1-b1a2-7e53-9f60-8c3d4e5f6071", "channel": "webhook", "endpoint": "crm-sync", "status": "queued" },
    { "id": "0192f4c1-b2a3-7f64-a071-9d4e5f607182", "channel": "email", "endpoint": "smtp-default", "status": "queued" },
    { "id": "0192f4c1-b3a4-7085-b182-ae5f60718293", "channel": "sms", "endpoint": "twilio-default", "status": "queued" }
  ]
}`}
/>

### Scope and non-goals

In scope for this first release:

- One Rust package producing a shared library and three binaries: `notifier-api`, `notifier-worker`, and `notifier-migrate`.
- One multi-stage container image that contains all three binaries, plus a Compose stack for local Postgres, migrations, API, and worker.
- Postgres persistence with SQL migrations, a durable delivery table, and `FOR UPDATE SKIP LOCKED` claiming.
- Multi-app rows, app-scoped bearer tokens, and separate `notify` and `admin` scopes.
- Server-side routing rules stored per app and event, with first-match semantics and endpoint validation.
- Versioned templates stored in Postgres, edited through an admin API, and pinned at intake.
- Four channel drivers behind one trait: Discord webhook, SMTP email, Twilio SMS, signed generic webhook.
- Idempotent intake, retries, dead-letter state, manual retry, and aggregate/per-delivery status.
- A per-replica in-process token bucket keyed by app, with `429` and `Retry-After` on overflow.
- A checked-in seed migration that bootstraps the initial template and routing rules for a new environment.
- No automatic fallback when an SMS fails permanently; the delivery dead-letters and the caller decides what to do next.
- Structured logs, liveness/readiness endpoints, and end-to-end tests against Postgres plus a local webhook sink.

Explicitly out of scope for this release:

- A web UI, template editor UI, or routing-rule builder UI.
- Per-user notification preferences, opt-outs, quiet hours, or a recipient directory.
- Scheduling, digests, campaigns, or time-windowed delivery.
- Inbound event ingestion, workflow branching, or rule chaining beyond first-match.
- Attachments, rich HTML email, or provider-specific rich payloads.
- Multi-region deployment, exactly-once delivery, and automatic provider failover.
- A globally accurate or distributed rate limiter; the in-process bucket is per API replica.
- Automatic cross-channel fallback, including email or secondary-SMS delivery after an SMS failure.
- Kubernetes manifests, Helm charts, or production orchestration beyond the container image.
- A separate message broker; Postgres is the queue for this slice.

<Callout id="assumptions" tone="info">

Assumptions: a managed or self-hosted Postgres is available, the API and worker run as separate containers from the same image, Docker Compose is available for local development, provider credentials are supplied through environment variables, and callers can tolerate at-least-once delivery. Routing rules are app-level policy, not a stored per-user preference system; the caller supplies the recipient profile that rules inspect. Rate limits are deliberately per replica, so the effective global limit scales with API replica count.

</Callout>

### Architecture

<Diagram
  id="architecture"
  caption="The API writes intent and resolved deliveries; the worker owns every provider call. Both processes share Postgres and configuration, not memory."
  frame="show"
>

```html
<div class="diagram-panel" data-rough>
  <div class="diagram-band">
    <div class="diagram-label">Calling apps</div>
    <div class="diagram-row">
      <div class="diagram-box">App A</div>
      <div class="diagram-box">App B</div>
      <div class="diagram-box">CI job</div>
    </div>
  </div>
  <div class="diagram-arrow">↓ HTTPS + scoped bearer token</div>
  <div class="diagram-grid">
    <div class="diagram-card diagram-wide">
      <strong>notifier-api</strong>
      <span class="diagram-muted">auth · validate · routing resolution · template pin · fan-out insert</span>
      <span class="diagram-muted">admin API: templates · routing rules</span>
    </div>
    <div class="diagram-card">
      <strong>notifier-worker</strong>
      <span class="diagram-muted">claim due rows · load pinned template · render · send · record attempt</span>
      <span class="diagram-muted">scale horizontally · SKIP LOCKED</span>
    </div>
  </div>
  <div class="diagram-arrow">↕ SQL</div>
  <div class="diagram-card diagram-wide">
    <strong>Postgres</strong>
    <span class="diagram-muted">notifications · deliveries · delivery_attempts · routing_rules · templates</span>
  </div>
  <div class="diagram-arrow">↓ provider calls from workers only</div>
  <div class="diagram-row">
    <div class="diagram-pill">Discord</div>
    <div class="diagram-pill">Email / SMTP</div>
    <div class="diagram-pill">SMS / Twilio</div>
    <div class="diagram-pill">Signed webhook</div>
  </div>
</div>
```

```css
.diagram-panel {
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.diagram-band {
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.diagram-label {
  color: var(--wf-muted);
  font-size: 0.78rem;
  letter-spacing: 0.04em;
  text-transform: uppercase;
}
.diagram-row {
  display: flex;
  flex-wrap: wrap;
  gap: 10px;
}
.diagram-grid {
  display: grid;
  grid-template-columns: 1.2fr 1fr;
  gap: 10px;
}
.diagram-card,
.diagram-box {
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 12px 14px;
  border: 1px solid var(--wf-line);
  border-radius: 10px;
  background: var(--wf-card);
}
.diagram-wide {
  border-color: var(--wf-accent);
  background: var(--wf-accent-soft);
}
.diagram-arrow {
  color: var(--wf-muted);
  font-size: 0.85rem;
  text-align: center;
}
```

</Diagram>

The API is stateless apart from its database pool; any number of API replicas can sit behind a load balancer. The worker is also stateless: claim ownership is a database row with a lease, so a killed worker's rows become claimable again when the lease expires. Neither process holds accepted work in memory.

### Packaging and local runtime

One multi-stage `Dockerfile` builds the three release binaries into a single runtime image. The image contains `notifier-api`, `notifier-worker`, and `notifier-migrate`; the Compose service chooses which command to run. The runtime stage carries CA certificates, runs as a non-root user, and reads configuration and secrets from environment variables. There are no separate API and worker images to drift apart.

<Table
  id="compose-services"
  columns={["Compose service", "Image / command", "Depends on", "Purpose"]}
  rows={[
    ["postgres", "postgres:19 with a named volume", "none", "Durable database; healthcheck gates the rest of the stack"],
    ["migrate", "notifier image, notifier-migrate", "postgres healthy", "Applies schema and seed migrations, then exits successfully"],
    ["api", "notifier image, notifier-api", "migrate completed", "Serves public and admin HTTP on port 8080"],
    ["worker", "notifier image, notifier-worker", "migrate completed", "Claims deliveries, renders templates, calls providers"]
  ]}
/>

`docker compose up --build` is the local acceptance path. Compose is a development and smoke-test tool, not a production orchestrator; production runs the same image with the API, worker, and migration commands under whatever scheduler the deployment uses.

### Decisions that are expensive to reverse

<Callout id="core-decisions" tone="decision">

The stable model is **notification → deliveries → attempts**, with routing and templates resolved before insert. A notification is the caller's intent; a delivery is one resolved channel target with its own retry lifecycle; an attempt is one provider call. The delivery row records the routing rule and template version that produced it. Provider payloads, rendered text, and retry state stay inside the worker and attempts. Changing this later would change the API response, the schema, and every driver.

</Callout>

<Table
  id="hard-decisions"
  columns={["Decision", "Chosen shape", "Why it is hard to undo"]}
  rows={[
    ["Delivery granularity", "One delivery row per resolved routing action", "Retries, status, dead letters, and manual retry are per channel; callers and dashboards depend on it"],
    ["Routing ownership", "Server-side app-scoped rules; callers send event, data, and recipient context", "The wire contract no longer carries channel choices; moving routing back to callers breaks every integration"],
    ["Template lifecycle", "Immutable versions in Postgres; notifications pin name plus version", "Queued work must render the same content after an edit; dropping version pinning changes auditability and message semantics"],
    ["Queue mechanism", "Postgres deliveries claimed with FOR UPDATE SKIP LOCKED", "The worker protocol, lease fields, and concurrency guarantees live in the schema"],
    ["Tenancy and scopes", "app_id on every owned row; bearer tokens carry notify or admin scope", "Retrofitting ownership and authorization into data, indexes, and handlers is a migration and security rewrite"],
    ["Delivery semantics", "At-least-once with an idempotency key on intake and delivery id on outbound webhooks", "Callers build dedupe and acknowledgment around the stated guarantee"],
    ["Endpoint trust", "Only deployment-configured endpoints and credentials; rules reference endpoint ids", "Prevents SSRF and secret exposure by construction; loosening it later is a security regression"],
    ["Packaging", "One container image with API, worker, and migrate commands; Compose for local", "Image tags, deployment jobs, and local workflow depend on the single-image contract"],
    ["Rate limiting", "Per-replica in-process token bucket keyed by app_id", "The effective global limit scales with API replicas; capacity expectations and 429 behavior depend on it"],
    ["SMS failure policy", "Permanent SMS failure dead-letters; no automatic cross-channel fallback", "Routing semantics, cost, and duplicate behavior depend on the caller handling the failure"],
    ["Bootstrap content", "Checked-in seed migration applied by notifier-migrate", "Every new environment gets the same initial templates and rule set, tied to configured endpoint ids"],
    ["Aggregate status", "Derived from delivery rows rather than stored twice", "One source of truth; avoids transactionally updating a second status column"]
  ]}
/>

### Data model

<DataModel
  id="schema"
  entities={[
    {
      id: "notifications",
      name: "notifications",
      fields: [
        { name: "id", type: "uuid", pk: true },
        { name: "app_id", type: "text" },
        { name: "idempotency_key", type: "text", nullable: true },
        { name: "request_hash", type: "text" },
        { name: "event", type: "text" },
        { name: "template_name", type: "text" },
        { name: "template_version", type: "integer" },
        { name: "recipient", type: "jsonb", nullable: true },
        { name: "data", type: "jsonb" },
        { name: "created_at", type: "timestamptz" }
      ]
    },
    {
      id: "deliveries",
      name: "deliveries",
      fields: [
        { name: "id", type: "uuid", pk: true },
        { name: "notification_id", type: "uuid", fk: "notifications.id" },
        { name: "app_id", type: "text" },
        { name: "routing_rule_id", type: "uuid", fk: "routing_rules.id", nullable: true },
        { name: "channel", type: "text" },
        { name: "endpoint_id", type: "text" },
        { name: "recipient", type: "text", nullable: true },
        { name: "status", type: "text" },
        { name: "attempt_count", type: "integer" },
        { name: "next_attempt_at", type: "timestamptz" },
        { name: "locked_by", type: "text", nullable: true },
        { name: "locked_at", type: "timestamptz", nullable: true },
        { name: "lease_expires_at", type: "timestamptz", nullable: true },
        { name: "last_error", type: "text", nullable: true },
        { name: "created_at", type: "timestamptz" },
        { name: "updated_at", type: "timestamptz" }
      ]
    },
    {
      id: "delivery_attempts",
      name: "delivery_attempts",
      fields: [
        { name: "id", type: "uuid", pk: true },
        { name: "delivery_id", type: "uuid", fk: "deliveries.id" },
        { name: "attempt_no", type: "integer" },
        { name: "started_at", type: "timestamptz" },
        { name: "finished_at", type: "timestamptz", nullable: true },
        { name: "outcome", type: "text" },
        { name: "provider_ref", type: "text", nullable: true },
        { name: "error_code", type: "text", nullable: true },
        { name: "error_message", type: "text", nullable: true }
      ]
    },
    {
      id: "templates",
      name: "templates",
      fields: [
        { name: "id", type: "uuid", pk: true },
        { name: "app_id", type: "text" },
        { name: "name", type: "text" },
        { name: "version", type: "integer" },
        { name: "subject", type: "text", nullable: true },
        { name: "default_body", type: "text" },
        { name: "channel_bodies", type: "jsonb" },
        { name: "is_current", type: "boolean" },
        { name: "created_at", type: "timestamptz" }
      ]
    },
    {
      id: "routing_rules",
      name: "routing_rules",
      fields: [
        { name: "id", type: "uuid", pk: true },
        { name: "app_id", type: "text" },
        { name: "event", type: "text" },
        { name: "rule_set_version", type: "integer" },
        { name: "priority", type: "integer" },
        { name: "match", type: "jsonb" },
        { name: "actions", type: "jsonb" },
        { name: "enabled", type: "boolean" },
        { name: "created_at", type: "timestamptz" },
        { name: "updated_at", type: "timestamptz" }
      ]
    }
  ]}
  relations={[
    { from: "deliveries", to: "notifications", kind: "1-n" },
    { from: "delivery_attempts", to: "deliveries", kind: "1-n" },
    { from: "deliveries", to: "routing_rules", kind: "1-n" }
  ]}
/>

Key constraints and conventions:

- `notifications` has a partial unique index on `(app_id, idempotency_key)` where the key is not null. A replay with the same key and the same `request_hash` returns the original notification; a different payload returns `409 Conflict`. `request_hash` is SHA-256 over the canonical serialized envelope (event, data, recipient) so whitespace-only differences replay instead of conflicting.
- `deliveries.status` is one of `queued`, `sending`, `delivered`, or `dead`. There is no stored notification status; the API computes it from its deliveries.
- `deliveries` has an index on `(status, next_attempt_at)` for the claim query. `locked_by`, `locked_at`, and `lease_expires_at` make worker ownership explicit and recoverable.
- `delivery_attempts` is append-only. It carries provider ids, error codes, and timings for incident review; it is not part of the caller contract.
- `templates` rows are immutable versions. `is_current` is true for exactly one row per `(app_id, name)`, enforced by a partial unique index. A notification pins `template_name` and `template_version`.
- `routing_rules` are app- and event-scoped, ordered by ascending `priority`, and evaluated with JSONB containment against a context object. A replacement creates a new `rule_set_version`, disables the prior rows, and inserts the new set in one transaction; prior rows are retained so a delivery's `routing_rule_id` stays valid.
- `deliveries.routing_rule_id` records which rule produced the target even after the rule set changes; it is nullable for manual or future non-rule targets.
- A checked-in seed migration (`migrations/0002_seed_default_content.sql`) inserts the initial template version and rule-set version for the `default` app. It references endpoint ids that must exist in deployment configuration; readiness fails if they do not.
- Timestamps use `timestamptz` and database `now()` so multiple API and worker instances agree on due time and lease expiry.

<AnnotatedCode
  id="schema-sql"
  filename="migrations/0001_init.sql"
  language="sql"
  code={`CREATE TABLE notifications (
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
  ON delivery_attempts(delivery_id, attempt_no);`}
  annotations={[
    { lines: "14-16", label: "Idempotency boundary", note: "Unique per app only when a key is supplied; NULL keys stay valid for fire-and-forget callers." },
    { lines: "34-36", label: "One current version", note: "Version rows are immutable; this partial index makes the active template unambiguous." },
    { lines: "38-54", label: "Versioned ordered policy", note: "Each replacement gets a new rule_set_version; the partial unique index keeps exactly one active rule per priority." },
    { lines: "79-80", label: "Claim index", note: "The worker's due-row query uses this index; keep the status and time order stable." }
  ]}
/>

### Bootstrap content

`notifier-migrate` applies the schema migration and then `migrations/0002_seed_default_content.sql`. The seed inserts a first template version and a first routing-rule set for the `default` app. It is checked in, reviewed with the schema, and runs once per database. Endpoint ids in the seed are deployment contracts: if `ops-alerts`, `smtp-default`, `twilio-default`, or `crm-sync` are missing from configuration, readiness fails before intake starts.

<Code
  id="seed-sql"
  filename="migrations/0002_seed_default_content.sql"
  language="sql"
  caption="Seed only bootstrap content; functional changes should use the admin API so validation and versioning apply."
  code={`INSERT INTO templates
  (id, app_id, name, version, subject, default_body, channel_bodies, is_current)
VALUES
  ('00000000-0000-7000-8000-000000000001', 'default', 'build_failed', 1,
   'Build failed: {{ data.repo }}',
   'Build {{ data.repo }} failed. {{ data.run_url }}',
   '{"discord":"**Build failed:** {{ data.repo }}","sms":"Build failed: {{ data.repo }}"}'::jsonb,
   true);

INSERT INTO routing_rules
  (id, app_id, event, rule_set_version, priority, match, actions, enabled)
VALUES
  ('00000000-0000-7000-8000-000000000010', 'default', 'build_failed', 1, 10,
   '{"recipient":{"attributes":{"tier":"oncall"}}}'::jsonb,
   '[{"channel":"discord","endpoint":"ops-alerts"},{"channel":"webhook","endpoint":"crm-sync"},{"channel":"email","endpoint":"smtp-default","to":"recipient.email"},{"channel":"sms","endpoint":"twilio-default","to":"recipient.phone"}]'::jsonb,
   true),
  ('00000000-0000-7000-8000-000000000011', 'default', 'build_failed', 1, 100,
   '{}'::jsonb,
   '[{"channel":"discord","endpoint":"ops-alerts"},{"channel":"webhook","endpoint":"crm-sync"}]'::jsonb,
   true);`}
/>

### Routing rules

Routing is resolved in the API before any rows are written. For an app and event, enabled rules are loaded in ascending priority order and the first rule whose JSONB `match` is contained by the routing context wins. An empty `match` is the catch-all. The context is:

```json
{
  "event": "build_failed",
  "recipient": {
    "id": "oncall-primary",
    "email": "oncall@example.com",
    "phone": "+15551234567",
    "attributes": { "tier": "oncall" }
  }
}
```

An action is `{ "channel": ..., "endpoint": ..., "to": ... }`. `endpoint` must exist in deployment configuration, belong to the same app, and match the action's channel. Discord and webhook actions must omit `to`; email and SMS actions must supply one of the allowed paths (`recipient.email`, `recipient.phone`, `recipient.discord_id`). If the path is missing or empty, intake returns `422 recipient_attribute_missing`; if no rule matches, it returns `422 no_route`. Validation happens both when a rule set is saved and again at intake, because endpoint configuration can change between deploys.

First-match is deliberate. It makes the result deterministic, keeps the fan-out explainable, and avoids duplicate deliveries from overlapping rules. Chaining, fallthrough, and per-user preferences are later features; a rule set can already express "on-call gets everything, everyone else gets the ops channels" by ordering the specific rule before the catch-all.

### Templates

Templates are stored in Postgres as immutable versions. `PUT /v1/templates/{name}` inserts the next version and, when `activate` is true, flips `is_current` in the same transaction. The API validates that `default_body` and every `channel_bodies` value compile under minijinja before committing. `subject` is optional and used only for email.

At intake, the API resolves the current version and stores `template_name` and `template_version` on the notification. The worker loads that exact version, selects `channel_bodies[channel]` when present, otherwise `default_body`, and renders with strict-undefined mode. A missing variable is a permanent delivery error; it is recorded and dead-lettered rather than retried. Rendering at send time keeps intake fast, while version pinning prevents a later edit from changing already-accepted work.

The worker caches compiled templates by `(app_id, name, version)` and evicts entries on a periodic interval or when a version lookup misses. It never reads `is_current`; only the pinned version matters.

### Delivery lifecycle

<Mermaid
  id="delivery-state"
  caption="Retry decisions are made per delivery; one channel can be dead while another is delivered."
  source={"stateDiagram-v2\n  [*] --> Queued: fan-out insert\n  Queued --> Sending: worker claim with SKIP LOCKED\n  Sending --> Delivered: provider accepts\n  Sending --> Queued: retryable failure + attempts left\n  Sending --> Dead: permanent failure or attempts exhausted\n  Dead --> Queued: manual retry\n  Delivered --> [*]\n  Dead --> [*]"}
/>

The worker polls on a fixed interval (default 250 ms) and claims a batch with one transaction. The claim query selects due rows, including `sending` rows whose lease has expired, locks them with `FOR UPDATE SKIP LOCKED`, and marks them owned by this worker. Because the lock is skipped rather than waited on, two workers claim disjoint rows without a coordination service.

<AnnotatedCode
  id="claim-query"
  filename="src/store/postgres.rs"
  language="sql"
  code={`WITH due AS (
  SELECT id
  FROM deliveries
  WHERE (status = 'queued' AND next_attempt_at <= now())
     OR (status = 'sending' AND lease_expires_at < now())
  ORDER BY next_attempt_at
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
RETURNING d.*;`}
  annotations={[
    { lines: "2-8", label: "Due and stale rows", note: "A crashed worker's sending row is reclaimable once its lease expires; queued rows are due by next_attempt_at." },
    { lines: "9-10", label: "Disjoint claims", note: "SKIP LOCKED is the whole concurrency contract; no external queue or advisory lock is needed." },
    { lines: "12-18", label: "Lease ownership", note: "The lease must exceed the send timeout so a live provider call cannot be reclaimed mid-flight." }
  ]}
/>

After the claim, the worker renders the pinned template, loads the endpoint configuration, and calls the driver outside the claim transaction. It then records the attempt and transitions the delivery in a short transaction. A stale `sending` row older than the lease is reclaimable, which covers a crash after the claim but before the outcome is written. Set the lease to at least twice the provider timeout (default 5 minutes) so this is a recovery path, not a normal race.

Failure classification is central and lives beside the driver:

- Retryable: connection errors, timeouts, HTTP `408`, `429`, `5xx`, and provider-specific transient codes. Honor `Retry-After` when present.
- Permanent: request-shape errors, authentication failures, unknown recipient, `4xx` other than `408`/`429`, and template render failures.
- SMS permanent failure: the SMS delivery dead-letters. The worker does not create an email fallback, a secondary-SMS delivery, or a new notification. The caller can retry the dead delivery or create a new notification for another channel.
- Backoff: 30 s, 2 min, 10 min, 1 h, 6 h with ±20% jitter, capped at six attempts. The exact schedule belongs in config, not in each driver.

### Public API

All app-facing endpoints require `Authorization: Bearer <token>`. Tokens resolve to an `app_id` and a scope set in configuration; the request body never supplies an app id. JSON bodies are strict: unknown fields are rejected. Every authenticated request also passes through the per-replica, per-app token bucket; an exhausted bucket returns `429` with `Retry-After`.

<Endpoint
  id="api-create"
  method="POST"
  path="/v1/notifications"
  summary="Resolve routing and enqueue a notification"
  auth="Bearer token with notify scope"
  params={[
    { name: "Idempotency-Key", in: "header", type: "string", required: false, description: "Caller-generated key scoped to the authenticated app. Replays with the same body return the original notification." },
    { name: "event", in: "body", type: "string", required: true, description: "Logical event name used for routing and template lookup." },
    { name: "data", in: "body", type: "object", required: true, description: "Template variables available as data.* during rendering." },
    { name: "recipient", in: "body", type: "object", required: false, description: "App-scoped recipient context: id, email, phone, discord_id, and free-form attributes. Required fields depend on the matched rule's actions." }
  ]}
  request={{
    contentType: "application/json",
    example: '{"event":"build_failed","data":{"repo":"notifier","branch":"main","run_url":"https://ci.example.com/runs/42"},"recipient":{"id":"oncall-primary","email":"oncall@example.com","phone":"+15551234567","attributes":{"tier":"oncall"}}}'
  }}
  responses={[
    { status: "202", description: "Routing resolved, template version pinned, notification and deliveries created.", example: '{"id":"0192f4c1-a8b2-7c31-9f4e-6a1d2b3c4d5e","status":"queued","template":{"name":"build_failed","version":7},"deliveries":[{"id":"0192f4c1-b0a1-7d42-8e5f-7b2c3d4e5f60","channel":"discord","endpoint":"ops-alerts","status":"queued"}]}' },
    { status: "200", description: "Idempotent replay of an existing notification; response is the stored state." },
    { status: "400", description: "Malformed JSON or unknown field." },
    { status: "401", description: "Missing or invalid bearer token." },
    { status: "409", description: "Idempotency key reused with a different request hash." },
    { status: "422", description: "No matching rule, missing recipient attribute, unknown active template, or endpoint/channel mismatch." },
    { status: "413", description: "Request body exceeds the configured size limit." },
    { status: "429", description: "Per-app token bucket exhausted on this API replica; honor Retry-After." }
  ]}
>

Resolves the first matching rule for the app and event, validates every action, pins the current template version, and inserts the notification plus one queued delivery per action in a single transaction. If the rule set cannot produce at least one delivery, nothing is inserted.

</Endpoint>

<Endpoint
  id="api-status"
  method="GET"
  path="/v1/notifications/{id}"
  summary="Read aggregate and per-delivery status"
  auth="Bearer token with notify scope"
  params={[
    { name: "id", in: "path", type: "string", required: true, description: "Notification id returned by the create endpoint." }
  ]}
  responses={[
    { status: "200", description: "Current state.", example: '{"id":"0192f4c1-a8b2-7c31-9f4e-6a1d2b3c4d5e","status":"partially_delivered","template":{"name":"build_failed","version":7},"deliveries":[{"id":"0192f4c1-b0a1-7d42-8e5f-7b2c3d4e5f60","channel":"discord","status":"delivered","attempt_count":1},{"id":"0192f4c1-b1a2-7e53-9f60-8c3d4e5f6071","channel":"webhook","status":"dead","attempt_count":6,"last_error":"upstream 503"}]}' },
    { status: "401", description: "Missing or invalid bearer token." },
    { status: "404", description: "Notification does not exist or belongs to another app." }
  ]}
>

Aggregate status is computed from deliveries: `queued` when none have started, `in_progress` when any is sending, `delivered` when all are delivered, `failed` when all are dead, and `partially_delivered` for any mixed terminal state. The endpoint is scoped to the authenticated app, so another app's id returns `404`, not `403`.

</Endpoint>

<Endpoint
  id="api-retry"
  method="POST"
  path="/v1/deliveries/{id}/retry"
  summary="Requeue a dead delivery"
  auth="Bearer token with notify scope"
  params={[
    { name: "id", in: "path", type: "string", required: true, description: "Dead delivery id owned by the authenticated app." }
  ]}
  responses={[
    { status: "202", description: "Delivery reset to queued with a fresh next_attempt_at." },
    { status: "401", description: "Missing or invalid bearer token." },
    { status: "404", description: "Delivery not found for this app." },
    { status: "409", description: "Delivery is not in the dead state." }
  ]}
>

Manual retry is an operator escape hatch for a dead letter after an upstream outage is resolved. It does not reset `attempt_count`; the attempt history stays intact and the next attempt is recorded normally.

</Endpoint>

`GET /healthz` returns liveness only. `GET /readyz` checks Postgres connectivity, schema version, loaded configuration, and endpoint references. Neither requires a bearer token, and neither is part of the caller-facing versioned API.

### Admin API

Admin endpoints require a token with the `admin` scope and operate only on the token's app. A routing-rule write supersedes the active set for an event by creating a new version and disabling the prior rows in one transaction; the old rows stay for delivery audit. Template writes create new versions rather than mutating existing rows.

<Endpoint
  id="api-template-put"
  method="PUT"
  path="/v1/templates/{name}"
  summary="Create a new template version"
  auth="Bearer token with admin scope"
  params={[
    { name: "name", in: "path", type: "string", required: true, description: "Template name referenced by the event." },
    { name: "subject", in: "body", type: "string", required: false, description: "Email subject template. Ignored for non-email channels." },
    { name: "default_body", in: "body", type: "string", required: true, description: "Fallback body used when no channel override exists." },
    { name: "channel_bodies", in: "body", type: "object", required: false, description: "Per-channel body overrides keyed by discord, email, sms, or webhook." },
    { name: "activate", in: "body", type: "boolean", required: false, description: "When true, make this the current version. Defaults to true." }
  ]}
  request={{
    contentType: "application/json",
    example: '{"subject":"Build failed: {{ data.repo }}","default_body":"Build {{ data.repo }} failed. {{ data.run_url }}","channel_bodies":{"discord":"**Build failed:** {{ data.repo }}","sms":"Build failed: {{ data.repo }}"},"activate":true}'
  }}
  responses={[
    { status: "201", description: "New immutable version created and optionally activated.", example: '{"name":"build_failed","version":7,"is_current":true}' },
    { status: "401", description: "Missing or invalid bearer token." },
    { status: "403", description: "Token lacks admin scope." },
    { status: "422", description: "Template syntax error, empty body, or unknown channel key." },
    { status: "429", description: "Per-app token bucket exhausted on this API replica." }
  ]}
>

Compiles every body under minijinja before committing, inserts the next version, and flips the current marker in one transaction. Existing notifications keep their pinned version; new notifications resolve the new current version.

</Endpoint>

<Endpoint
  id="api-rules-put"
  method="PUT"
  path="/v1/routing-rules/{event}"
  summary="Replace the ordered rule set for an event"
  auth="Bearer token with admin scope"
  params={[
    { name: "event", in: "path", type: "string", required: true, description: "Event whose rule set is being replaced." },
    { name: "rules", in: "body", type: "array", required: true, description: "Ordered rules with priority, match, actions, and enabled. Replaces the event's existing set atomically." }
  ]}
  request={{
    contentType: "application/json",
    example: '{"rules":[{"priority":10,"match":{"recipient":{"attributes":{"tier":"oncall"}}},"actions":[{"channel":"discord","endpoint":"ops-alerts"},{"channel":"email","endpoint":"smtp-default","to":"recipient.email"}]},{"priority":100,"match":{},"actions":[{"channel":"discord","endpoint":"ops-alerts"}]}]}'
  }}
  responses={[
    { status: "200", description: "New rule-set version created and validated.", example: '{"event":"build_failed","rule_set_version":3,"rules":2}' },
    { status: "401", description: "Missing or invalid bearer token." },
    { status: "403", description: "Token lacks admin scope." },
    { status: "409", description: "Duplicate priorities or a conflicting concurrent replacement." },
    { status: "422", description: "Unknown endpoint, endpoint/app or endpoint/channel mismatch, invalid action, or missing catch-all." },
    { status: "429", description: "Per-app token bucket exhausted on this API replica." }
  ]}
>

Validates every endpoint reference, channel, and recipient path before writing. The new set is inserted with the next `rule_set_version`; the prior set is disabled in the same transaction. A rule set with no reachable action is rejected; a catch-all is recommended but not required.

</Endpoint>

<Table
  id="admin-surface"
  columns={["Method", "Path", "Scope", "Purpose"]}
  rows={[
    ["GET", "/v1/templates/{name}", "admin", "Read the current template and version metadata"],
    ["GET", "/v1/templates/{name}/versions/{version}", "admin", "Inspect a pinned version for audit"],
    ["GET", "/v1/routing-rules/{event}", "admin", "Read the current ordered rule set"],
    ["GET", "/readyz", "none", "API readiness; worker has its own readiness probe"]
  ]}
/>

### Channel adapters

<Table
  id="channels"
  columns={["Channel", "Transport", "Deployment config", "Recipient", "Success", "Notes"]}
  rows={[
    ["Discord", "POST to a configured webhook URL", "Endpoint id, app id, webhook URL env var", "None; endpoint owns destination", "2xx", "Send content plus allowed_mentions parse=[] to suppress pings; reject over 2000 chars as permanent"],
    ["Email", "SMTP via lettre, STARTTLS/TLS", "Endpoint id, app id, SMTP URL or host credentials env vars, from address", "Resolved from recipient.email", "250 accepted", "Plain text; subject comes from the pinned template; SPF/DKIM remain deployment work"],
    ["SMS", "Twilio Messages REST API", "Endpoint id, app id, account SID/auth token env vars, from number", "Resolved from recipient.phone", "201 created", "Form-encoded request; 429 honors Retry-After; permanent failure dead-letters with no automatic fallback"],
    ["Webhook", "POST JSON to a configured HTTPS URL", "Endpoint id, app id, URL, signing secret env var", "None; endpoint owns destination", "2xx", "HMAC-SHA256 signature, delivery id, timestamp, no redirects, private-address blocking"]
  ]}
/>

All four implement the same async trait. Endpoint resolution happens in the worker from deployment configuration, so a driver receives a `ResolvedTarget` containing only the non-secret destination data it needs.

<AnnotatedCode
  id="driver-trait"
  filename="src/providers/mod.rs"
  language="rust"
  code={`#[async_trait]
pub trait ChannelDriver: Send + Sync {
    fn channel(&self) -> Channel;

    async fn send(
        &self,
        message: &RenderedMessage,
        target: &ResolvedTarget,
    ) -> Result<Receipt, DriverError>;
}

pub struct DriverError {
    pub code: &'static str,
    pub retryable: bool,
    pub message: String,
}`}
  annotations={[
    { lines: "5-9", label: "One provider boundary", note: "Drivers never touch the database or retry loop; they translate one rendered message into one provider call." },
    { lines: "11-15", label: "Classification contract", note: "Each driver decides retryable vs permanent; the worker owns backoff and attempt limits." }
  ]}
/>

The generic webhook is the reference implementation and the easiest end-to-end test target. It sends:

```json
{
  "event": "notification",
  "notification_id": "0192f4c1-a8b2-7c31-9f4e-6a1d2b3c4d5e",
  "delivery_id": "0192f4c1-b1a2-7e53-9f60-8c3d4e5f6071",
  "event_name": "build_failed",
  "template": { "name": "build_failed", "version": 7 },
  "data": { "repo": "notifier", "run_url": "https://ci.example.com/runs/42" },
  "text": "Build notifier failed. https://ci.example.com/runs/42"
}
```

with `X-Notifier-Delivery-Id`, `X-Notifier-Timestamp`, and `X-Notifier-Signature: v1=<hex hmac_sha256(secret, timestamp + "." + raw_body)>`. Receivers should reject timestamps older than five minutes and compare signatures in constant time. Redirects are disabled, and the URL must resolve to a public address; this blocks the obvious SSRF paths even though endpoints are deployment-configured.

### Configuration

Endpoint configuration is deployment-owned. Secrets are references, never values. API tokens are configured per app and scope so the same deployment can serve multiple apps without sharing credentials.

```toml
[server]
bind = "0.0.0.0:8080"
max_actions_per_rule = 20
request_limit_kb = 256

[rate_limit]
requests_per_minute = 600
burst = 100

[database]
url_env = "DATABASE_URL"
max_connections = 20

[worker]
worker_id_env = "HOSTNAME"
poll_interval_ms = 250
batch_size = 20
send_timeout_secs = 15
max_attempts = 6
lease_secs = 300
retention_days = 30

[[endpoints]]
id = "ops-alerts"
app_id = "default"
channel = "discord"
webhook_url_env = "DISCORD_OPS_URL"

[[endpoints]]
id = "smtp-default"
app_id = "default"
channel = "email"
from = "Notifier <notifications@example.com>"
smtp_url_env = "SMTP_URL"

[[endpoints]]
id = "twilio-default"
app_id = "default"
channel = "sms"
from = "+15550000000"
account_sid_env = "TWILIO_ACCOUNT_SID"
auth_token_env = "TWILIO_AUTH_TOKEN"

[[endpoints]]
id = "crm-sync"
app_id = "default"
channel = "webhook"
url = "https://crm.example.com/hooks/notifier"
signing_secret_env = "CRM_HOOK_SECRET"

[[api_keys]]
app_id = "default"
name = "ci"
token_env = "NOTIFIER_API_TOKEN"
scopes = ["notify"]

[[api_keys]]
app_id = "default"
name = "admin"
token_env = "NOTIFIER_ADMIN_TOKEN"
scopes = ["notify", "admin"]
```

The API and worker load the same file. The API needs server, rate limit, database, endpoints, and API keys. The worker needs database, worker, and endpoints. A mismatch in endpoint ids or an unresolved secret fails readiness rather than failing a delivery later.

Rate limiting is per app and per API replica. Each process keeps an in-memory token bucket keyed by `app_id`; the effective global limit is approximately `requests_per_minute × API replicas`. Set the per-replica values conservatively, or put a gateway in front if a strict global cap is required. The limiter is a protective control, not a billing meter; process restarts reset buckets.

### Security and operations

- **Authentication, scopes, and tenancy.** One bearer token maps to one `app_id` and a scope set. `notify` can create, read, and retry its own notifications; `admin` can additionally manage templates and routing rules. Tokens are read from environment variables at startup, compared in constant time, and never logged. Every row, query, and admin write is app-scoped; cross-app access returns `404`.
- **Input limits.** Body size 256 KB, at most 20 actions per matched rule, strict JSON, no unknown fields, and channel-specific recipient validation (email shape, E.164 for SMS). These limits protect Postgres and prevent an accidental fan-out storm.
- **Per-replica rate limiting.** Middleware keys an in-memory token bucket by `app_id` in each API process. An empty bucket returns `429` with `Retry-After`; buckets reset on restart and are not shared between replicas. This is a protective limit for SMS cost and database load, not a global quota.
- **No caller-controlled destinations.** Discord and generic webhook destinations come from deployment configuration. Callers cannot supply a URL, SMTP host, or Twilio credential. Routing rules can only reference endpoint ids that already exist for the app and channel. This is the primary SSRF and secret-exfiltration control.
- **Template and rule validation.** Template bodies are compiled before save; rule actions are validated against configured endpoints before replacement. Intake revalidates the resolved actions because configuration can change between an admin write and a notification.
- **Outbound webhook integrity.** Sign the timestamp plus raw body, include the delivery id, disable redirects, require HTTPS, and reject private/link-local resolutions. Receivers can dedupe by delivery id.
- **Worker safety.** The lease must exceed the provider timeout. Workers log claim ownership and release or expire leases predictably. A killed worker's rows are reclaimed after the lease; a live call is never intentionally reclaimed.
- **Logging.** Log app id, notification id, delivery id, channel, endpoint id, routing rule id, template version, attempt number, latency, and provider code. Do not log full recipient addresses, message bodies, API tokens, or webhook secrets. Redact provider responses.
- **Retention.** A periodic cleanup deletes notifications, deliveries, and attempts older than `retention_days` (default 30). Dead deliveries are retained for the same window so operators can inspect and retry them. Templates and routing rules are retained until explicitly replaced.
- **Migrations.** `notifier-migrate` runs `sqlx::migrate!` with a Postgres advisory lock, then exits. It applies both the schema migration and the checked-in seed migration. The API and worker check the schema version at startup and fail readiness if migrations are behind. Neither process runs migrations automatically.
- **Readiness.** API readiness checks Postgres, schema version, configuration, endpoint references, rate-limit settings, and at least one admin-capable key. Worker readiness checks Postgres, schema version, configuration, and endpoint references. Neither calls providers.
- **Metrics (phase 7).** Add counters for accepted notifications, rate-limited requests, route resolution outcomes, delivery outcomes by channel, retry counts, and queue age, plus a histogram for provider latency and claim wait time. Do not add a metrics dependency before the core flow is tested.

### File plan

<FileTree
  id="files"
  title="Repository changes"
  entries={[
    { path: "Cargo.toml", change: "modified", note: "Add HTTP, Postgres, template, provider, and crypto dependencies; declare the API, worker, and migrate binaries." },
    { path: "Dockerfile", change: "added", note: "Multi-stage build producing one runtime image with all three binaries." },
    { path: "compose.yaml", change: "added", note: "Local Postgres, migrate job, API, and worker with health-gated startup." },
    { path: ".dockerignore", change: "added", note: "Keep target, git data, and local secrets out of the build context." },
    { path: "src/main.rs", change: "removed", note: "The hello-world binary is replaced by explicit binaries and a shared library." },
    { path: "src/lib.rs", change: "added", note: "Shared modules and application wiring." },
    { path: "src/bin/notifier-api.rs", change: "added", note: "HTTP intake, status, retry, and admin API." },
    { path: "src/bin/notifier-worker.rs", change: "added", note: "Dispatcher loop, cleanup task, and graceful shutdown." },
    { path: "src/bin/notifier-migrate.rs", change: "added", note: "Advisory-locked sqlx migration runner for schema and seed migrations." },
    { path: "README.md", change: "modified", note: "Document the API, routing, templates, configuration, Compose smoke test, and rate limits." },
    { path: "config/notifier.toml", change: "added", note: "Checked-in example; real secrets stay in env vars." },
    { path: "migrations/0001_init.sql", change: "added", note: "Notifications, deliveries, attempts, templates, routing rules, and indexes." },
    { path: "migrations/0002_seed_default_content.sql", change: "added", note: "Bootstrap template version and routing-rule set for the default app." },
    { path: "src/config.rs", change: "added", note: "Typed TOML config, scopes, and environment-secret resolution." },
    { path: "src/error.rs", change: "added", note: "API error mapping and stable error codes." },
    { path: "src/auth.rs", change: "added", note: "Bearer token to app and scope resolution." },
    { path: "src/domain/mod.rs", change: "added", note: "Channel, status, notification, delivery, recipient, route, and template types." },
    { path: "src/store/mod.rs", change: "added", note: "Repository functions for intake, claim, transitions, status, templates, and rules." },
    { path: "src/store/postgres.rs", change: "added", note: "Postgres queries, transactions, and SKIP LOCKED claim." },
    { path: "src/routing.rs", change: "added", note: "Context construction, rule matching, action resolution, and validation." },
    { path: "src/templates.rs", change: "added", note: "Version creation, current selection, compile, and render." },
    { path: "src/api/mod.rs", change: "added", note: "Router, auth, rate-limit middleware, and health endpoints." },
    { path: "src/api/notifications.rs", change: "added", note: "Create, status, and retry handlers." },
    { path: "src/api/admin.rs", change: "added", note: "Template and routing-rule handlers." },
    { path: "src/rate_limit.rs", change: "added", note: "Per-app in-process token bucket and 429 response." },
    { path: "src/queue.rs", change: "added", note: "Worker loop, claim lease, backoff, and stale reclaim." },
    { path: "src/providers/mod.rs", change: "added", note: "ChannelDriver trait, errors, and receipt types." },
    { path: "src/providers/discord.rs", change: "added", note: "Discord webhook adapter." },
    { path: "src/providers/email.rs", change: "added", note: "SMTP adapter via lettre." },
    { path: "src/providers/sms.rs", change: "added", note: "Twilio Messages adapter." },
    { path: "src/providers/webhook.rs", change: "added", note: "Signed generic webhook adapter." },
    { path: "tests/api_contract.rs", change: "added", note: "Auth, scopes, strict JSON, routing, template pinning, idempotency, rate limiting, and cross-app isolation." },
    { path: "tests/delivery_flow.rs", change: "added", note: "API plus worker against Postgres, local webhook sink, retry, dead-letter, no-SMS-fallback, and signature assertions." }
  ]}
/>

<AnnotatedCode
  id="domain-types"
  filename="src/domain/mod.rs"
  language="rust"
  code={`pub enum Channel {
    Discord,
    Email,
    Sms,
    Webhook,
}

pub enum DeliveryStatus {
    Queued,
    Sending,
    Delivered,
    Dead,
}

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
    pub next_attempt_at: OffsetDateTime,
}`}
  annotations={[
    { lines: "1-6", label: "README channel set", note: "The four variants map directly to the documented notification types." },
    { lines: "8-13", label: "Per-target lifecycle", note: "A delivery is the retry unit; notification status is derived from these values." },
    { lines: "15-27", label: "Traceable target", note: "routing_rule_id records why the target exists; endpoint_id and recipient are resolved before insert." }
  ]}
/>

### Implementation order

<Table
  id="phases"
  columns={["Phase", "Work", "Exit check"]}
  rows={[
    ["0. Foundations", "Add dependencies, typed config, error type, Postgres pool, migrations, tracing, three binaries, health routes, the multi-stage Dockerfile, and Compose services.", "docker compose up --build starts Postgres, migrate, API, and worker; both processes report readiness"],
    ["1. Control plane", "Implement auth scopes, template versioning and admin API, routing-rule replacement and validation, and the checked-in bootstrap seed migration.", "notifier-migrate creates the default template and rule set; admin tests pass and cross-app access fails"],
    ["2. Intake", "Implement domain types, routing resolution, template pinning, create/status handlers, idempotency, fan-out transaction, and the per-app token bucket.", "Integration test posts an event, reads back pinned deliveries, and gets 429 with Retry-After after the burst"],
    ["3. Worker core", "Implement claim query, lease, renderer, attempt recording, backoff, retry, and cleanup.", "Two workers claim disjoint rows; render failure and lease reclaim are covered"],
    ["4. Webhook reference", "Implement signed generic webhook driver and local sink test.", "End-to-end test asserts 202, delivered status, HMAC, and attempt row"],
    ["5. Discord", "Implement Discord webhook adapter with mention suppression and length validation.", "Ignored env-gated test posts to a real webhook; unit test covers payload shape"],
    ["6. Email and SMS", "Implement SMTP and Twilio adapters with credential resolution and error classification.", "Ignored env-gated tests; unit tests cover address validation, 429 handling, and no SMS fallback"],
    ["7. Hardening", "Add retention cleanup, metrics, README and Compose documentation, container hardening, and operational runbooks.", "cargo fmt, clippy, full test suite, Compose smoke, and a manual curl smoke"]
  ]}
/>

Phase 1 comes before intake because routing and templates are now data, not code. The seed migration is the bootstrap path; after that, template and rule changes use the admin API. Phase 3 builds the worker; phase 4 is the delivery gate: until claim, lease, render, and attempt recording work against the generic webhook, adding Discord, email, or SMS only multiplies untested provider code.

### Risks and tradeoffs

- **Postgres is now a hard dependency.** The service cannot accept work without a database, and the worker cannot make progress during a database outage. Use a managed Postgres or a well-monitored self-hosted instance, connection pooling, and migrations with backups. The queue is durable, not highly available by itself.
- **First-match routing can surprise callers.** A broad catch-all at a lower priority silently wins if a specific rule's `match` does not line up with the recipient context. Rule validation should require a catch-all or require explicit acknowledgement, and the response should include the matched rule id so callers can debug.
- **Template edits create versions; the current template can change between releases.** Notifications pin versions, so queued work is stable, but two notifications accepted minutes apart can render different content. That is the intended tradeoff for database-managed templates.
- **Admin API is a control plane.** Template and rule writes can change behavior for every subsequent notification. Require the `admin` scope, audit writes, validate before commit, and never expose the admin token to notification callers.
- **At-least-once duplication.** A crash after a provider accepts but before the delivery row is updated causes a retry. Discord, email, and SMS cannot reliably dedupe; generic webhooks can use the delivery id. Document the guarantee and keep provider calls idempotent where the provider supports it.
- **Worker lease tuning.** A lease shorter than the provider timeout allows double sends; a lease much longer delays recovery. Keep the lease above twice the send timeout and alert on stale `sending` rows.
- **Provider drift and deliverability.** Discord payload rules, Twilio error codes, and SMTP behavior change independently. Drivers isolate that surface, but email deliverability (SPF, DKIM, DMARC, reputation) remains an operational responsibility outside this service.
- **Per-replica limits are soft.** The in-process token bucket protects each API process but not the fleet: N replicas allow roughly N times the configured rate, and a restart resets the bucket. Treat it as abuse protection and capacity relief, not a contractual quota. Add an SMS allowlist before exposing the service to untrusted callers.
- **No automatic SMS fallback.** A permanently failed SMS remains dead until a caller retries it or creates a new notification for another channel. That avoids duplicate cross-channel sends and hidden cost, but callers must own the escalation policy.
- **Container and migration ordering.** Compose must gate API and worker startup on a successful migration job, and Postgres must use a persistent volume. A production scheduler needs the same ordering; running a worker against an older schema is a correctness failure, not a transient error.
- **No recipient directory.** Routing rules inspect the caller-supplied recipient context; the service does not store user preferences or opt-outs. That keeps the first cut small but means a caller cannot ask "notify user 123 through their preferred channels" without sending the profile.

### Verification

<Checklist
  id="verification-plan"
  items={[
    { id: "static", label: "cargo fmt --check and cargo clippy --all-targets -- -D warnings pass" },
    { id: "migrate", label: "notifier-migrate applies schema and seed migrations from scratch and is a no-op on a second run" },
    { id: "compose", label: "docker compose up --build starts Postgres, migrate, API, and worker; API and worker become ready" },
    { id: "seed", label: "After migration, the default template and routing-rule set from the seed are queryable and usable" },
    { id: "unit", label: "Unit tests cover rule matching, action resolution, template compilation, strict-undefined rendering, retry classification, rate-limit buckets, and status aggregation" },
    { id: "contract", label: "Integration tests cover notify/admin scopes, strict JSON, no route, missing recipient attribute, unknown template, idempotent replay, and cross-app isolation" },
    { id: "ratelimit", label: "A burst beyond the per-app bucket returns 429 with Retry-After, and a second app has an independent bucket" },
    { id: "concurrency", label: "Two workers claim disjoint deliveries from the same due set under SKIP LOCKED" },
    { id: "e2e", label: "The real API and worker run against Postgres; a local webhook sink receives a signed payload and transitions to delivered" },
    { id: "retry", label: "A sink returning 503 causes retries with increasing next_attempt_at, then dead after the configured maximum" },
    { id: "permanent", label: "A sink returning 400 dead-letters immediately without consuming the retry budget" },
    { id: "sms", label: "A permanent SMS failure creates no fallback delivery and leaves the SMS delivery dead" },
    { id: "pinning", label: "A template update after intake does not change the rendered content of the already-accepted notification" },
    { id: "manual", label: "A documented Compose plus curl smoke uses the seeded template/rule set, posts a notification, polls status, and prints attempt rows" }
  ]}
/>

The end-to-end test is the acceptance test. It should start the real API router and a real worker against a temporary Postgres database, create a template and rule set through the admin API, run a local HTTP sink, post the example notification, and assert:

```text
PUT  /v1/templates/build_failed -> 201 version 1
PUT  /v1/routing-rules/build_failed -> 200
POST /v1/notifications -> 202 with notification id and delivery ids
GET  /v1/notifications/{id} -> delivered
sink receives X-Notifier-Delivery-Id and a valid X-Notifier-Signature
delivery_attempts has exactly one delivered row for that delivery
```

Then repeat with a sink that returns `503` twice and `204` on the third call; assert three attempt rows and a delivered state. Repeat with a `400`; assert one attempt and a dead state. Add a second API key for another app and assert its rules, templates, notifications, and deliveries are invisible to the first app. Add a rule-set update after intake and assert the first notification still renders the pinned version.

For real providers, keep env-gated ignored tests (`#[ignore]`) so CI stays hermetic: one Discord webhook, one SMTP inbox, one Twilio test number. They are release checks, not merge gates.
