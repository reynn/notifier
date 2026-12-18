# Notifier

A notification system that can be integrated as a middle man between your apps and users/other systems.

Callers submit one logical event with recipient context; the service resolves app-scoped routing rules, pins a database-managed template version, and stores one durable delivery per resolved target in Postgres. A separate worker renders and sends through Discord, SMTP email, Twilio SMS, or a signed generic webhook.

## Notification Types

- Discord
- Email
- SMS
- Webhook

## Status

Phases 0–7 are implemented:

- One Rust package (`edition = "2024"`) with a shared library and three binaries: `notifier-api`, `notifier-worker`, `notifier-migrate`.
- Typed TOML configuration with environment-variable secret references.
- Postgres schema and bootstrap seed migrations.
- Bearer-token authentication with `notify` and `admin` scopes, app-scoped by construction.
- Admin API for immutable template versions and atomic routing-rule replacement.
- Intake API: first-match routing resolution, template-version pinning, idempotent create, fan-out to one queued delivery per target, aggregate status, and dead-delivery retry.
- Worker core: `FOR UPDATE SKIP LOCKED` claiming with lease recovery, pinned-template rendering, attempt recording, retryable/permanent classification, configurable backoff with jitter, attempt limits, and retention cleanup. Workers claim only the channels they have drivers for.
- Signed generic webhook driver: HMAC-SHA256 over `timestamp.body`, stable JSON envelope, `Retry-After` support, redirects disabled, and HTTPS/public-destination checks.
- Discord webhook driver: mention suppression via `allowed_mentions.parse = []`, 2000-character limit as a permanent failure, and `Retry-After` (including Discord's JSON `retry_after`) support.
- SMTP email driver: plain-text messages via `lettre`, subject from the pinned template, cached transports, and SMTP 4xx/5xx classification.
- Twilio SMS driver: form-encoded Messages API calls with E.164 validation, `Retry-After` support on `429`, and permanent failures that dead-letter with no automatic fallback.
- Per-replica, per-app token bucket with `429` + `Retry-After`.
- Prometheus metrics from both processes at `/metrics`, with constant
  `component` and `host` labels and a backend-neutral metrics facade.
- `/healthz` liveness and `/readyz` readiness for both processes.
- Retention cleanup, a read-only container filesystem, dropped capabilities,
  and `no-new-privileges` in Compose.
- [Operational runbooks](docs/runbooks.md) for stale leases, duplicate sends,
  dead letters, rate limits, provider drift, and migration ordering.

See [PLAN.md](PLAN.md) for the full design and phase exit checks.

## Quick start (Compose)

```sh
docker compose up --build
curl -fsS http://127.0.0.1:8080/readyz
```

Compose starts Postgres, runs `notifier-migrate` once, then starts the API on port 8080 and the worker (health probes on 8081). The migration job must succeed before either process starts.

The committed `compose.yaml` environment contains development placeholders only. Replace them before using real providers.

Every notifier container runs as the non-root `notifier` user (uid 10001) with a read-only root filesystem, a writable `/tmp` tmpfs, all Linux capabilities dropped, and `no-new-privileges`. The runtime needs no disk writes or extra privileges; config is mounted read-only.

## Local without Docker

```sh
# 1. Start Postgres and create the database however you prefer.
export DATABASE_URL=postgres://notifier:notifier@127.0.0.1:5432/notifier

# 2. Migrate (applies schema + seed; safe to re-run).
cargo run --bin notifier-migrate

# 3. Start the processes.
cargo run --bin notifier-api
cargo run --bin notifier-worker
```

Configuration defaults to `config/notifier.toml`; set `NOTIFIER_CONFIG` to point elsewhere.

### Required environment variables

Endpoint credentials and API tokens are referenced by name in the config file; values come from the environment.

| Variable | Used by | Purpose |
| --- | --- | --- |
| `DATABASE_URL` | API, worker, migrate | Postgres connection string |
| `DISCORD_OPS_URL` | API, worker | Discord webhook endpoint |
| `SMTP_URL` | API, worker | SMTP relay URL |
| `TWILIO_ACCOUNT_SID`, `TWILIO_AUTH_TOKEN` | API, worker | Twilio credentials |
| `CRM_HOOK_SECRET` | API, worker | HMAC secret for the generic webhook |
| `NOTIFIER_API_TOKEN` | API | `notify`-scope token |
| `NOTIFIER_ADMIN_TOKEN` | API | `notify` + `admin` token |
| `NOTIFIER_CONFIG` | all | Optional config path override |
| `NOTIFIER_HOST` | all | Optional `host` label for `/metrics`; defaults to the container hostname |
| `RUST_LOG` | all | Log filter, default `info` |
| `NOTIFIER_LOG_FORMAT` | all | `json` for structured container logs |

A missing value does not crash the process. It makes `/readyz` return `503` with the missing variable names, so a deployment fails visibly instead of accepting work it cannot deliver. Structural config errors (duplicate endpoint ids, invalid channels, a lease shorter than twice the send timeout) fail startup. Duplicate token values also fail startup, because they would make app attribution ambiguous.

## Intake API

`POST /v1/notifications` requires a token with the `notify` scope. The caller supplies a logical event, template data, and optional recipient context; it never chooses an app, channel, or endpoint. The app is derived from the token.

```sh
curl -fsS -X POST http://127.0.0.1:8080/v1/notifications \
  -H "Authorization: Bearer $NOTIFIER_API_TOKEN" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: build-12345" \
  -d '{
    "event": "build_failed",
    "data": {
      "repo": "notifier",
      "run_url": "https://ci.example.com/runs/42"
    },
    "recipient": {
      "id": "oncall-primary",
      "email": "oncall@example.com",
      "phone": "+15551234567",
      "attributes": { "tier": "oncall" }
    }
  }'
```

The API resolves the first enabled rule whose `match` is contained by the routing context (`event` plus the supplied recipient), validates every action against current configuration, pins the current template version, and inserts the notification plus one `queued` delivery per target in a single transaction. It returns `202`:

```json
{
  "id": "01a26d4c-9061-76e7-bfef-5fd55e463dee",
  "status": "queued",
  "template": { "name": "build_failed", "version": 1 },
  "deliveries": [
    { "id": "01a26d4c-...", "channel": "discord", "endpoint": "ops-alerts", "status": "queued", "attempt_count": 0 }
  ]
}
```

Error codes:

| Status | Code | Meaning |
| --- | --- | --- |
| `422` | `no_route` | No enabled rule matched the event and recipient. |
| `422` | `unknown_template` | The event has no current template. |
| `422` | `recipient_attribute_missing` | A matched email/SMS action needs a recipient value the caller omitted. |
| `422` | `invalid_recipient` | The supplied email or phone is malformed, or an action no longer matches configuration. |
| `409` | `idempotency_conflict` | The key was reused with a different request body. |
| `429` | `rate_limited` | The app's token bucket is empty; retry after the `Retry-After` seconds. |

### Idempotency

Send `Idempotency-Key` to make retries safe. The key is scoped to the authenticated app. A replay with the same canonical body returns `200` and the original notification instead of creating duplicate deliveries. Canonical hashing ignores JSON whitespace and key order, but a different event, data, or recipient returns `409`.

### Status and retry

```sh
curl -fsS -H "Authorization: Bearer $NOTIFIER_API_TOKEN" \
  http://127.0.0.1:8080/v1/notifications/01a26d4c-9061-76e7-bfef-5fd55e463dee

curl -fsS -X POST -H "Authorization: Bearer $NOTIFIER_API_TOKEN" \
  http://127.0.0.1:8080/v1/deliveries/01a26d4c-b0a1-7d42-8e5f-7b2c3d4e5f60/retry
```

Aggregate status is derived, not stored: `queued` when no delivery has started, `in_progress` while any is sending or mixed with queued work, `delivered` when all succeeded, `failed` when all are dead, and `partially_delivered` for a mixed terminal set. Reads are app-scoped, so another app's id returns `404`.

`POST /v1/deliveries/{id}/retry` only requeues a `dead` delivery; it preserves attempt history and returns `409 delivery_not_dead` otherwise. The worker claims and processes it like any other queued delivery.

### Rate limiting

Each API process keeps an in-memory token bucket per app, configured by `[rate_limit]` (`requests_per_minute`, `burst`). It applies to every authenticated request and returns `429` with `Retry-After` when exhausted. This is per-replica abuse protection, not a fleet-wide quota: N replicas allow roughly N times the configured rate.

## Webhook deliveries

The generic webhook is the reference driver. A webhook endpoint sets `url` and `signing_secret_env`; the secret is read from the environment at send time.

The worker POSTs a stable JSON envelope to that URL:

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

Every request carries `X-Notifier-Delivery-Id`, `X-Notifier-Timestamp` (Unix seconds), and `X-Notifier-Signature: v1=<hex hmac_sha256(secret, timestamp + "." + raw_body)>`. Verify the signature against the exact bytes received, reject timestamps older than five minutes, compare in constant time, and dedupe on the delivery id. Redirects are disabled, and production URLs must be HTTPS and resolve to a public address. `408`, `429`, and `5xx` are retried (honoring `Retry-After`); other `4xx` responses are permanent.

## Admin API

Admin routes require a token with the `admin` scope. The app is derived from the token; it is never accepted from the request body. Cross-app reads return `404`.

### Templates

Templates are immutable versions. `PUT` inserts the next version and, when `activate` is true, makes it current in the same transaction. Bodies are compiled with minijinja before commit.

```sh
curl -fsS -X PUT http://127.0.0.1:8080/v1/templates/build_failed \
  -H "Authorization: Bearer $NOTIFIER_ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "subject": "Build failed: {{ data.repo }}",
    "default_body": "Build {{ data.repo }} failed. {{ data.run_url }}",
    "channel_bodies": {
      "discord": "**Build failed:** {{ data.repo }}",
      "sms": "Build failed: {{ data.repo }}"
    },
    "activate": true
  }'

curl -fsS -H "Authorization: Bearer $NOTIFIER_ADMIN_TOKEN" \
  http://127.0.0.1:8080/v1/templates/build_failed
curl -fsS -H "Authorization: Bearer $NOTIFIER_ADMIN_TOKEN" \
  http://127.0.0.1:8080/v1/templates/build_failed/versions/1
```

Unknown channel keys, empty bodies, and template syntax errors return `422 template_invalid`. Unknown JSON fields return `400 invalid_json`.

### Routing rules

`PUT` replaces the active rule set for one event. Prior rows are disabled, not deleted, so delivery audit links stay valid. The new set gets the next `rule_set_version`.

```sh
curl -fsS -X PUT http://127.0.0.1:8080/v1/routing-rules/build_failed \
  -H "Authorization: Bearer $NOTIFIER_ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "rules": [
      {
        "priority": 10,
        "match": { "recipient": { "attributes": { "tier": "oncall" } } },
        "actions": [
          { "channel": "discord", "endpoint": "ops-alerts" },
          { "channel": "email", "endpoint": "smtp-default", "to": "recipient.email" }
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
  }'

curl -fsS -H "Authorization: Bearer $NOTIFIER_ADMIN_TOKEN" \
  http://127.0.0.1:8080/v1/routing-rules/build_failed
```

Validation rejects duplicate priorities (`409 duplicate_priority`), unknown or cross-app endpoints, channel mismatches, wrong recipient paths, and a missing enabled catch-all (`422 invalid_rule_set`). Rules can only reference endpoint ids that exist in deployment configuration.

### Health probes

```sh
curl -fsS http://127.0.0.1:8080/healthz   # liveness only
curl -fsS http://127.0.0.1:8080/readyz    # database, schema, config
curl -fsS http://127.0.0.1:8081/readyz    # worker readiness
```

`/readyz` verifies Postgres connectivity, that every embedded migration has been applied, and that this role's secrets resolve. It never calls a provider. The worker process does not mount the admin routes. Compose publishes the worker probe on `8081` and the API on `8080`.

### Metrics

Both processes expose Prometheus text format (`text/plain; version=0.0.4`) at `GET /metrics`: the API on its server port and the worker on `worker.health_bind`. The metrics endpoint is unauthenticated like the health probes; keep it on the internal network or behind the same access control as the probes.

```sh
curl -fsS http://127.0.0.1:8080/metrics   # component="api"
curl -fsS http://127.0.0.1:8081/metrics   # component="worker"
```

Every series carries constant `component` (`api` or `worker`) and `host` labels, so one scrape job can distinguish both process roles and individual replicas even when targets are aggregated. Set `NOTIFIER_HOST` to choose the label explicitly; otherwise the container hostname is used.

| Metric | Type | Labels | Meaning |
| --- | --- | --- | --- |
| `notifier_build_info` | gauge | `version` | Always `1`; carries build metadata. |
| `notifier_notifications_accepted_total` | counter | `app_id` | Notifications inserted into the queue. |
| `notifier_notifications_replayed_total` | counter | `app_id` | Idempotent replays returning the original notification. |
| `notifier_rate_limited_total` | counter | `app_id` | Requests rejected by the per-replica token bucket. |
| `notifier_route_resolutions_total` | counter | `outcome` | `matched`, `no_route`, or `invalid_actions`. |
| `notifier_deliveries_total` | counter | `channel`, `outcome` | Delivery attempts by result (`delivered`, `retry`, `dead`, `exhausted`). |
| `notifier_retries_total` | counter | `channel` | Retries scheduled. |
| `notifier_provider_latency_seconds` | histogram | `channel` | Provider call latency. |
| `notifier_claim_wait_seconds` | histogram | `channel` | Time from due to claimed. |
| `notifier_queue_oldest_due_seconds` | gauge | — | Age of the oldest due queued delivery. |
| `notifier_cleanup_deleted_rows_total` | counter | `relation` | Rows deleted by retention cleanup. |

Domain code emits events through `src/metrics/mod.rs`, a backend-neutral facade. Prometheus is the first backend (`src/metrics/prom.rs`); adding another backend means implementing `MetricsSink` and registering it in the hub, not editing call sites. See [docs/runbooks.md](docs/runbooks.md#metrics-scrape-and-alerting) for a scrape example and suggested alerts.

## Scripted examples

`scripts/` contains one runnable file per example in this README, all accepting
`-b/--base-url URL` (or `BASE_URL`) so they can target a local process, Compose,
or a remote deployment.

```sh
export BASE_URL=http://127.0.0.1:8080
export NOTIFIER_API_TOKEN=dev-notify-token      # Compose development token
export NOTIFIER_ADMIN_TOKEN=dev-admin-token     # Compose development token

./scripts/01-send-oncall.sh                     # 202 with four deliveries
./scripts/03-idempotency.sh                     # 202, 200 replay, 409 conflict
./scripts/06-put-template.sh deploy_finished    # 201 immutable version
./scripts/07-put-rules.sh deploy_finished       # atomic rule-set replacement
./scripts/08-retry-dead.sh                      # requeue a dead delivery
./scripts/10-inspect-db.sh                      # recent rows
```

See [scripts/README.md](scripts/README.md) for the full list and per-script
parameters. Scripts `08` and `10` use a local `psql` when `DATABASE_URL` is set,
otherwise they run `docker compose exec postgres psql`.

## Migrations

`notifier-migrate` applies `migrations/` under sqlx's advisory lock and exits. The API and worker never migrate; they report not-ready when the schema is behind.

- `0001_init.sql` creates notifications, templates, routing rules, deliveries, attempts, and their indexes.
- `0002_seed_default_content.sql` bootstraps the default `build_failed` template and rule set. It references the endpoint ids `ops-alerts`, `smtp-default`, `twilio-default`, and `crm-sync`, which must exist in configuration.

## Layout

```text
src/lib.rs                  shared library and embedded migrations
src/config.rs               typed config, validation, readiness problems
src/db.rs                   Postgres pool, schema check, migration runner
src/domain/mod.rs           channels, templates, rules, delivery types
src/auth.rs                 bearer tokens, SHA-256 comparisons, scopes
src/templates.rs            compile, validate, and render templates
src/routing.rs              rule-set validation, context matching, action resolution
src/rate_limit.rs           per-replica per-app token bucket
src/metrics/mod.rs          backend-neutral metrics facade and host label
src/metrics/prom.rs         Prometheus sink and text exposition
src/providers/mod.rs        channel-driver boundary and registry
src/providers/http.rs       shared client, destination safety, HTTP classification
src/providers/webhook.rs    signed generic webhook driver
src/providers/discord.rs    Discord webhook driver
src/providers/email.rs      SMTP email driver
src/providers/sms.rs        Twilio SMS driver
src/queue.rs                worker loop, lease, render cache, retry, cleanup
src/store/postgres.rs       template, rule, notification, and delivery SQL
src/api/mod.rs              routers, probes, auth-aware state
src/api/admin.rs            template and rule handlers
src/api/notifications.rs    intake, status, and retry handlers
src/api/extract.rs          strict JSON body extractor
src/error.rs                API error codes and responses
src/telemetry.rs            log setup
src/shutdown.rs             Ctrl-C / SIGTERM handling
src/bin/notifier-api.rs     HTTP process
src/bin/notifier-worker.rs  delivery process
src/bin/notifier-migrate.rs migration process
config/notifier.toml        checked-in example configuration
migrations/                 schema and seed SQL
scripts/                    one runnable example per README walkthrough
docs/runbooks.md            operational runbooks and metrics alerts
```

## Checks

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Database-backed tests are skipped unless a disposable Postgres is provided. The Compose stack ships PostgreSQL 19; start just the database and create a scratch database:

```sh
docker compose up -d postgres
docker compose exec -T postgres \
  psql -U notifier -d postgres -c 'CREATE DATABASE notifier_test'

NOTIFIER_TEST_DATABASE_URL=postgres://notifier:notifier@127.0.0.1:5432/notifier_test \
  cargo test
```

The suite covers the admin control plane (`tests/admin_api.rs`), intake/idempotency/status/retry and per-app rate limiting (`tests/intake_api.rs`), worker claiming/lease/render/retry/cleanup (`tests/worker_core.rs`), signed webhook delivery/retry/dead-letter against a local sink (`tests/delivery_flow.rs`), and router wiring plus Prometheus exposition (`tests/health.rs`).

Compose smoke, including the metrics endpoints:

```sh
docker compose up -d --build
for i in $(seq 1 40); do
  docker inspect -f '{{.State.Health.Status}}' notifier-api-1 | grep -q healthy &&
    docker inspect -f '{{.State.Health.Status}}' notifier-worker-1 | grep -q healthy && break
  sleep 1
done

curl -fsS http://127.0.0.1:8080/metrics | grep 'notifier_build_info'
curl -fsS http://127.0.0.1:8081/metrics | grep 'notifier_build_info'

curl -fsS -X POST http://127.0.0.1:8080/v1/notifications \
  -H 'Authorization: Bearer dev-notify-token' \
  -H 'Content-Type: application/json' \
  -d '{"event":"build_failed","data":{"repo":"notifier","run_url":"https://ci.example.com/runs/1"},"recipient":{"email":"ops@example.com"}}'
sleep 5
curl -fsS http://127.0.0.1:8080/metrics | grep notifier_notifications_accepted_total
curl -fsS http://127.0.0.1:8081/metrics | grep notifier_deliveries_total
```

Real-provider checks are `#[ignore]`d so CI stays hermetic:

```sh
NOTIFIER_TEST_DISCORD_WEBHOOK_URL=https://discord.com/api/webhooks/... \
  cargo test --lib posts_to_a_real_discord_webhook -- --ignored

NOTIFIER_TEST_SMTP_URL=smtp://user:pass@smtp.example.com:587 \
NOTIFIER_TEST_EMAIL_TO=you@example.com \
  cargo test --lib sends_to_a_real_smtp_server -- --ignored

NOTIFIER_TEST_TWILIO_ACCOUNT_SID=AC... \
NOTIFIER_TEST_TWILIO_AUTH_TOKEN=... \
NOTIFIER_TEST_TWILIO_FROM=+15550000000 \
NOTIFIER_TEST_TWILIO_TO=+15551234567 \
  cargo test --lib sends_to_a_real_twilio_number -- --ignored
```
