#!/usr/bin/env bash
# 02 — Send a notification that falls through to the catch-all rule
#      (Discord and webhook only).
#
# Usage: NOTIFIER_API_TOKEN=... ./scripts/02-send-catchall.sh [EVENT] [-b URL]

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$SCRIPT_DIR/lib.sh"
need_curl
need_json

usage() {
  cat <<EOF
Send a non-on-call notification and watch the catch-all rule win.

Usage: $(script_name) [EVENT] [options]

  EVENT    event name (default: build_failed)

$(base_url_help)
EOF
}

parse_common "$@"
if [[ $HELP == 1 ]]; then usage; exit 0; fi
require_notify

EVENT="${ARGS[0]:-build_failed}"

BODY=$(jq -n --arg event "$EVENT" '{
  event: $event,
  data: {
    repo: "notifier",
    run_url: "https://ci.example.com/runs/43"
  },
  recipient: {
    id: "random-dev",
    attributes: { tier: "standard" }
  }
}')

api POST /v1/notifications "$NOTIFY_TOKEN" -d "$BODY" \
  | jq '{id, status, template, deliveries: [.deliveries[] | {channel, endpoint, status}]}'
