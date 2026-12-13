# Notifier

A notification system that can be integrated as a middle man between your apps and users/other systems.

Callers submit one logical event with recipient context; the service resolves app-scoped routing rules, pins a database-managed template version, and stores one durable delivery per resolved target in Postgres. A separate worker renders and sends through Discord, SMTP email, Twilio SMS, or a signed generic webhook.

## Notification Types

- Discord
- Email
- SMS
- Webhook

## Status

Phases 0–1 are implemented:

- One Rust package (`edition = "2024"`) with a shared library and three binaries: `notifier-api`, `notifier-worker`, `notifier-migrate`.
- Typed TOML configuration with environment-variable secret references.
- Postgres schema and bootstrap seed migrations.
- Bearer-token authentication with `notify` and `admin` scopes, app-scoped by construction.
- Admin API for immutable template versions and atomic routing-rule replacement.
- `/healthz` liveness and `/readyz` readiness for both processes.
- One multi-stage `Dockerfile` and a local `compose.yaml` stack.

Intake, delivery, and providers land in phases 2–7. See [PLAN.md](PLAN.md) for the full design and phase exit checks.

## Quick start (Compose)

```sh
docker compose up --build
curl -fsS http://127.0.0.1:8080/readyz
```

Compose starts Postgres, runs `notifier-migrate` once, then starts the API on port 8080 and the worker (health probes on 8081). The migration job must succeed before either process starts.

The committed `compose.yaml` environment contains development placeholders only. Replace them before using real providers.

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
| `DISCORD_OPS_URL` | worker | Discord webhook endpoint |
| `SMTP_URL` | worker | SMTP relay URL |
| `TWILIO_ACCOUNT_SID`, `TWILIO_AUTH_TOKEN` | worker | Twilio credentials |
| `CRM_HOOK_SECRET` | worker | HMAC secret for the generic webhook |
| `NOTIFIER_API_TOKEN` | API | `notify`-scope token |
| `NOTIFIER_ADMIN_TOKEN` | API | `notify` + `admin` token |
| `NOTIFIER_CONFIG` | all | Optional config path override |
| `RUST_LOG` | all | Log filter, default `info` |
| `NOTIFIER_LOG_FORMAT` | all | `json` for structured container logs |

A missing value does not crash the process. It makes `/readyz` return `503` with the missing variable names, so a deployment fails visibly instead of accepting work it cannot deliver. Structural config errors (duplicate endpoint ids, invalid channels, a lease shorter than twice the send timeout) fail startup. Duplicate token values also fail startup, because they would make app attribution ambiguous.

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

`/readyz` verifies Postgres connectivity, that every embedded migration has been applied, and that this role's secrets resolve. It never calls a provider. The worker process does not mount the admin routes.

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
src/routing.rs              rule-set validation
src/store/postgres.rs       template and rule SQL
src/api/mod.rs              routers, probes, auth-aware state
src/api/admin.rs            template and rule handlers
src/api/extract.rs          strict JSON body extractor
src/error.rs                API error codes and responses
src/telemetry.rs            log setup
src/shutdown.rs             Ctrl-C / SIGTERM handling
src/bin/notifier-api.rs     HTTP process
src/bin/notifier-worker.rs  delivery process
src/bin/notifier-migrate.rs migration process
config/notifier.toml        checked-in example configuration
migrations/                 schema and seed SQL
```

## Checks

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Database-backed admin tests are skipped unless a disposable Postgres is provided:

```sh
NOTIFIER_TEST_DATABASE_URL=postgres://notifier@127.0.0.1:55432/notifier_test \
  cargo test --test admin_api
```
