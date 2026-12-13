# Example scripts

One script per example from the Phase 2 walkthrough. Each one accepts
`-b/--base-url URL` (or `BASE_URL`) so it can target a local process, the
Compose stack, or a remote deployment.

## Common setup

```sh
export BASE_URL=http://127.0.0.1:8080
export NOTIFIER_API_TOKEN=...     # notify scope
export NOTIFIER_ADMIN_TOKEN=...   # notify + admin scope
export DATABASE_URL=...           # only for 08 and 10 when psql is installed

./scripts/01-send-oncall.sh
```

Against the Compose stack:

```sh
export BASE_URL=http://127.0.0.1:8080
export NOTIFIER_API_TOKEN=dev-notify-token
export NOTIFIER_ADMIN_TOKEN=dev-admin-token

./scripts/01-send-oncall.sh
```

`08` and `10` use a local `psql` when available; otherwise they run
`docker compose exec postgres psql`, so no client install is needed while the
Compose stack is up.

## Scripts

| Script | What it demonstrates |
| --- | --- |
| `01-send-oncall.sh` | On-call rule: Discord, webhook, email, SMS fan-out |
| `02-send-catchall.sh` | Catch-all rule: Discord + webhook only |
| `03-idempotency.sh` | `202` create, `200` replay, `409` changed body |
| `04-status.sh` | Create (or reuse) a notification and read aggregate status |
| `05-failures.sh` | `no_route`, `recipient_attribute_missing`, `invalid_recipient` |
| `06-put-template.sh` | Insert and activate an immutable template version |
| `07-put-rules.sh` | Atomically replace a routing rule set |
| `08-retry-dead.sh` | Requeue a dead delivery, preserving attempt history |
| `09-rate-limit.sh` | Burst requests and print `429` with `Retry-After` |
| `10-inspect-db.sh` | Query recent notification and delivery rows |

Every script prints `--help`:

```sh
./scripts/06-put-template.sh --help
```

## Parameters

Positional arguments and environment variables are documented in each script's
usage. A few useful ones:

```sh
# Different event and idempotency key
./scripts/01-send-oncall.sh deploy_finished deploy-42

# Custom template content
SUBJECT='Deployed {{ data.service }}' \
DISCORD_BODY=':rocket: {{ data.service }} -> {{ data.env }}' \
SMS_BODY='' \
  ./scripts/06-put-template.sh deploy_finished

# Rules pointing at different endpoints
TIER=oncall DISCORD_ENDPOINT=ops-alerts WEBHOOK_ENDPOINT=crm-sync \
  ./scripts/07-put-rules.sh deploy_finished

# Target another host
./scripts/01-send-oncall.sh -b https://notifier.example.com
```

Rate limiting: the checked-in config is 600/minute with a burst of 100. To
actually see a `429`, temporarily set `[rate_limit] burst = 2` in
`config/notifier.toml` and restart the API.
