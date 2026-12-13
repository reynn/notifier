#!/usr/bin/env bash
# 01 — Send a notification that matches the on-call rule (Discord, webhook,
#      email, SMS).
#
# Usage: NOTIFIER_API_TOKEN=... ./scripts/01-send-oncall.sh [EVENT] [IDEMPOTENCY_KEY] [-b URL]

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$SCRIPT_DIR/lib.sh"
need_curl
need_json

usage() {
  cat <<EOF
Send an on-call notification.

Usage: $(script_name) [EVENT] [IDEMPOTENCY_KEY] [options]

  EVENT              event name (default: build_failed)
  IDEMPOTENCY_KEY    optional Idempotency-Key header

$(base_url_help)
EOF
}

parse_common "$@"
if [[ $HELP == 1 ]]; then usage; exit 0; fi
require_notify

EVENT="${ARGS[0]:-build_failed}"
KEY="${ARGS[1]:-}"

BODY=$(jq -n --arg event "$EVENT" '{
  event: $event,
  data: {
    repo: "notifier",
    run_url: "https://ci.example.com/runs/42"
  },
  recipient: {
    id: "oncall-primary",
    email: "oncall@example.com",
    phone: "+15551234567",
    attributes: { tier: "oncall" }
  }
}')

if [[ -n "$KEY" ]]; then
  api POST /v1/notifications "$NOTIFY_TOKEN" \
    -H "Idempotency-Key: $KEY" -d "$BODY" | jq .
else
  api POST /v1/notifications "$NOTIFY_TOKEN" -d "$BODY" | jq .
fi
