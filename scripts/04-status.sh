#!/usr/bin/env bash
# 04 — Read status for a notification. Creates one when no id is supplied.
#
# Usage: NOTIFIER_API_TOKEN=... ./scripts/04-status.sh [NOTIFICATION_ID] [EVENT] [-b URL]

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$SCRIPT_DIR/lib.sh"
need_curl
need_json

usage() {
  cat <<EOF
Read the aggregate and per-delivery status of a notification.

Usage: $(script_name) [NOTIFICATION_ID] [EVENT] [options]

  NOTIFICATION_ID    existing notification id; omit to create one first
  EVENT              event used when creating (default: build_failed)

$(base_url_help)
EOF
}

parse_common "$@"
if [[ $HELP == 1 ]]; then usage; exit 0; fi
require_notify

ID="${ARGS[0]:-}"
EVENT="${ARGS[1]:-build_failed}"

if [[ -z "$ID" ]]; then
  BODY=$(jq -n --arg event "$EVENT" '{
    event: $event,
    data: { repo: "notifier", run_url: "https://ci.example.com/runs/44" },
    recipient: {
      id: "oncall-primary",
      email: "oncall@example.com",
      phone: "+15551234567",
      attributes: { tier: "oncall" }
    }
  }')
  ID=$(api POST /v1/notifications "$NOTIFY_TOKEN" -d "$BODY" | jq -r '.id')
  note "created notification $ID"
fi

api GET "/v1/notifications/$ID" "$NOTIFY_TOKEN" | jq .
