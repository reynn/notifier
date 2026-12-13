#!/usr/bin/env bash
# 08 — Requeue a dead delivery, demonstrating the manual retry path.
#
# Usage: NOTIFIER_API_TOKEN=... ./scripts/08-retry-dead.sh [DELIVERY_ID] [-b URL]
#
# Without an id, the script takes the newest queued delivery and marks it dead
# first, because the worker that would dead-letter naturally arrives in Phase 3.
# Database access uses psql + DATABASE_URL, or the Compose Postgres service.

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$SCRIPT_DIR/lib.sh"
need_curl
need_json

usage() {
  cat <<EOF
Requeue a dead delivery.

Usage: $(script_name) [DELIVERY_ID] [options]

  DELIVERY_ID    delivery to retry; omit to pick and dead-letter the newest
                 queued delivery

$(base_url_help)
EOF
}

parse_common "$@"
if [[ $HELP == 1 ]]; then usage; exit 0; fi
require_notify

UUID_RE='^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$'
ID="${ARGS[0]:-}"

if [[ -z "$ID" ]]; then
  ID=$(db -tAc "SELECT id FROM deliveries WHERE status = 'queued' ORDER BY created_at DESC, id DESC LIMIT 1" | tr -d '[:space:]')
  [[ -n "$ID" ]] || die "no queued delivery found; run 01-send-oncall.sh first"
  note "picked queued delivery $ID"
fi

[[ "$ID" =~ $UUID_RE ]] || die "not a delivery uuid: $ID"

note "== force it into the dead state =="
db -c "UPDATE deliveries
       SET status = 'dead', attempt_count = 6, last_error = 'manual demo failure'
       WHERE id = '$ID'" >/dev/null
db -c "SELECT id, status, attempt_count, last_error FROM deliveries WHERE id = '$ID'"

note ""
note "== POST /v1/deliveries/$ID/retry =="
show_request POST "/v1/deliveries/$ID/retry" "$NOTIFY_TOKEN"

note ""
note "== row after retry =="
db -c "SELECT id, status, attempt_count, next_attempt_at FROM deliveries WHERE id = '$ID'"
