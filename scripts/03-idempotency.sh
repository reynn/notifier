#!/usr/bin/env bash
# 03 — Show idempotent replay and the conflicting-body case.
#
# Usage: NOTIFIER_API_TOKEN=... ./scripts/03-idempotency.sh [EVENT] [IDEMPOTENCY_KEY] [-b URL]

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$SCRIPT_DIR/lib.sh"
need_curl
need_json

usage() {
  cat <<EOF
Demonstrate Idempotency-Key replay semantics.

Usage: $(script_name) [EVENT] [IDEMPOTENCY_KEY] [options]

  EVENT              event name (default: build_failed)
  IDEMPOTENCY_KEY    key to reuse (default: demo-<epoch seconds>)

$(base_url_help)
EOF
}

parse_common "$@"
if [[ $HELP == 1 ]]; then usage; exit 0; fi
require_notify

EVENT="${ARGS[0]:-build_failed}"
KEY="${ARGS[1]:-demo-$(date +%s)}"

BODY=$(jq -n --arg event "$EVENT" '{
  event: $event,
  data: { repo: "notifier", run_url: "https://ci.example.com/runs/42" },
  recipient: {
    id: "oncall-primary",
    email: "oncall@example.com",
    phone: "+15551234567",
    attributes: { tier: "oncall" }
  }
}')

CHANGED=$(jq -n --arg event "$EVENT" '{
  event: $event,
  data: { repo: "changed-payload" }
}')

note "key: $KEY"
note ""
note "== first request (expect 202) =="
show_request POST /v1/notifications "$NOTIFY_TOKEN" \
  -H "Idempotency-Key: $KEY" -d "$BODY"

note ""
note "== replay with the same body (expect 200, same ids) =="
show_request POST /v1/notifications "$NOTIFY_TOKEN" \
  -H "Idempotency-Key: $KEY" -d "$BODY"

note ""
note "== same key, different body (expect 409 idempotency_conflict) =="
show_request POST /v1/notifications "$NOTIFY_TOKEN" \
  -H "Idempotency-Key: $KEY" -d "$CHANGED"
