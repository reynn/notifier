# Operational runbooks

Phase 7 hardening leaves a few failure modes that need a human decision. Each
section below names the symptom, the first checks, and the action to take. All
SQL assumes the `notifier` database; run it through `psql` or
`docker compose exec -T postgres psql -U notifier -d notifier`. Replace `$1`
placeholders with the id you are investigating.

## Stale `sending` deliveries

**Symptom.** A delivery is stuck in `sending`, the caller sees `in_progress`,
and `notifier_queue_oldest_due_seconds` keeps climbing on the worker.

A claimed row holds a lease. If the worker dies, the row is recovered by the
lease, not by an operator. Only intervene after the lease has clearly expired
and the worker is running.

```sql
SELECT id, channel, endpoint_id, attempt_count, locked_by,
       locked_at, lease_expires_at,
       now() - lease_expires_at AS overdue_by
FROM deliveries
WHERE status = 'sending'
ORDER BY lease_expires_at;
```

- If `overdue_by` is negative or small, the lease is still valid. Wait.
- If the lease has expired and no worker is reclaiming it, check worker logs
  for claim-loop errors and confirm `/readyz` on the worker.
- If a worker is known to be permanently gone, restart or replace it. The claim
  loop will recover expired leases automatically.

The claim loop recovers expired leases on its own. If you must force one row
because no worker will run again, use the statement below, but only after the
lease has expired:

```sql
UPDATE deliveries
SET status = 'queued', locked_by = NULL, locked_at = NULL, lease_expires_at = NULL
WHERE id = $1 AND status = 'sending' AND lease_expires_at < now();
```

Do not force this while the owning worker may still be inside a provider call;
that is how duplicate sends happen. Keep `worker.lease_secs` above twice
`worker.send_timeout_secs` (config validation enforces this).

## Duplicate deliveries (at-least-once)

**Symptom.** A provider reports two sends for one delivery id, usually after a
crash or timeout between the provider accepting and the worker recording the
outcome.

The service guarantees at-least-once delivery. It cannot make Discord, SMTP,
or SMS idempotent. Generic webhook receivers must dedupe on
`X-Notifier-Delivery-Id` or the `delivery_id` field in the body.

```sql
SELECT delivery_id, attempt_no, started_at, finished_at, outcome, provider_ref
FROM delivery_attempts
WHERE delivery_id = $1
ORDER BY attempt_no;
```

Mitigations:

- Keep the worker lease comfortably above the provider timeout and keep the
  provider timeout bounded by `worker.send_timeout_secs`.
- Prefer provider idempotency features where they exist (for example a webhook
  receiver's own dedupe store).
- If a duplicate already happened, do not delete attempt history. Record the
  incident and confirm both attempts are visible here.

## Dead-letter retry

**Symptom.** A delivery is `dead` and the notification is `failed` or
`partially_delivered`.

Inspect the last error before retrying:

```sql
SELECT d.id, d.channel, d.endpoint_id, d.attempt_count, d.last_error,
       a.attempt_no, a.outcome, a.error_code, a.error_message
FROM deliveries d
LEFT JOIN delivery_attempts a ON a.delivery_id = d.id
WHERE d.status = 'dead'
ORDER BY d.updated_at DESC
LIMIT 20;
```

Fix the cause first (endpoint credential, destination, template, provider
outage), then requeue through the API so attempt history and authorization are
preserved:

```sh
curl -fsS -X POST -H "Authorization: Bearer $NOTIFIER_API_TOKEN" \
  http://127.0.0.1:8080/v1/deliveries/$DELIVERY_ID/retry
```

Direct SQL requeue is the last resort and must preserve `attempt_count`:

```sql
UPDATE deliveries
SET status = 'queued', next_attempt_at = now(), last_error = NULL
WHERE id = $1 AND status = 'dead';
```

A permanent SMS failure is intentionally not retried automatically and does
not fall back to another channel. See the next section before requeuing it.

## Permanent SMS failure and the no-fallback rule

**Symptom.** An SMS delivery is `dead` with a permanent provider error and no
email or webhook delivery exists.

This is expected. Permanent SMS failures dead-letter without an automatic
fallback, so a bad number cannot silently trigger a second channel and a second
charge. The caller owns escalation.

1. Inspect `error_code` / `error_message` and confirm the number is valid E.164
   and reachable.
2. Correct the recipient and create a new notification for the intended
   channel, or requeue only after the underlying cause is fixed.
3. If the same failure repeats, check Twilio account status, sender, and
   messaging policy rather than retrying blindly.

## Per-replica rate limits

**Symptom.** Clients get `429 rate_limited` even though fleet-wide traffic looks
under the configured rate, or one replica rejects while another accepts.

The token bucket is in-process. Each API replica enforces
`rate_limit.requests_per_minute × replicas` in aggregate, and restarts reset
the buckets.

- Confirm which process rejected the request (`notifier_rate_limited_total`
  carries `component="api"` and `host`).
- Treat the limit as abuse protection and capacity relief, not a billing quota.
- For a strict global cap, put a gateway or shared limiter in front. Do not
  raise the per-replica limit without checking provider cost, especially SMS.
- A restart clearing the bucket is expected, not a bug.

## Provider drift

**Symptom.** A channel that used to deliver starts failing, or payloads are
rejected with a new status or error shape.

Provider APIs and policies change independently of this service.

1. Check `notifier_deliveries_total` by `channel` and `outcome`, then the
   `delivery_attempts` rows for `error_code`.
2. Check the provider's status page and changelog for the channel.
3. Confirm the failure class is right: `408`/`429`/`5xx` and provider timeouts
   are retryable; other `4xx` are permanent. A provider that starts returning
   `4xx` for a formerly transient case will dead-letter quickly.
4. If a payload rule changed, update the driver and its unit tests. Do not add
   automatic fallback or retry loops as a workaround.
5. For email, SPF, DKIM, DMARC, and reputation remain deployment concerns even
   when SMTP itself succeeds.

## Migration ordering

**Symptom.** API or worker starts but `/readyz` returns `503`, or a process
reports that the schema is behind.

`notifier-migrate` applies `migrations/` under a Postgres advisory lock and
exits. The API and worker never migrate; they check the schema version at
startup. Compose gates both on `migrate` completing successfully.

For any other scheduler:

1. Run `notifier-migrate` as a one-shot job against the target database.
2. Wait for it to exit `0`.
3. Start or roll the API and worker only after that.
4. If readiness reports a schema mismatch, do not bypass it. Re-run the
   migration job and check its logs.

Never run a worker against an older schema. That is a correctness failure, not
a transient error.

## Retention cleanup

**Symptom.** Old notifications are still queryable, or the cleanup counter is
flat.

The worker runs cleanup at startup and every hour. It deletes notifications
older than `worker.retention_days` (default 30); deliveries and
`delivery_attempts` cascade with them. Dead deliveries are retained for the
same window so they can be inspected and retried.

- Confirm a worker is running with a registered driver; the claim loop owns
  cleanup.
- Check `notifier_cleanup_deleted_rows_total{relation="notifications"}`.
- Check worker logs for `retention cleanup complete` or `retention cleanup
  failed`.
- Cleanup is batched by notification age and is not a substitute for backups.

## Metrics scrape and alerting

Both processes expose Prometheus text format at `GET /metrics`: the API on its
server port (default `8080`) and the worker on `worker.health_bind` (default
`8081`). The worker does not serve the admin or intake routes.

Every series carries constant `component` (`api` or `worker`) and `host`
labels, so one scrape job can cover a mixed fleet:

```yaml
scrape_configs:
  - job_name: notifier
    metrics_path: /metrics
    static_configs:
      - targets: ["api-1:8080", "api-2:8080"]
        labels: { component: api }
      - targets: ["worker-1:8081", "worker-2:8081"]
        labels: { component: worker }
```

The `component` and `host` labels are emitted by the process itself; the
target labels above are only a convenience for dashboards. To name a host
explicitly, set `NOTIFIER_HOST`; otherwise the container hostname is used.

Suggested alerts:

- `notifier_queue_oldest_due_seconds > 300` for 10m: the queue is not draining.
- `rate(notifier_deliveries_total{outcome=~"dead|exhausted"}[5m]) > 0`: new
  terminal failures.
- `histogram_quantile(0.95, rate(notifier_provider_latency_seconds_bucket[5m]))`
  above the provider's expected latency: provider slowdown.
- `notifier_cleanup_deleted_rows_total` static for more than two hours: cleanup
  is not running.
