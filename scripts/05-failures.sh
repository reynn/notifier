#!/usr/bin/env bash
# 05 — Trigger the intake error paths: no route, missing recipient attribute,
#      and an invalid recipient value.
#
# Usage: NOTIFIER_API_TOKEN=... ./scripts/05-failures.sh [EVENT] [-b URL]

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$SCRIPT_DIR/lib.sh"
need_curl
need_json

usage() {
  cat <<EOF
Trigger common intake validation failures.

Usage: $(script_name) [EVENT] [options]

  EVENT    event name (default: build_failed)

$(base_url_help)
EOF
}

parse_common "$@"
if [[ $HELP == 1 ]]; then usage; exit 0; fi
require_notify

EVENT="${ARGS[0]:-build_failed}"

NO_ROUTE=$(jq -n --arg event "${EVENT}_never_configured" '{
  event: $event,
  data: {}
}')

MISSING=$(jq -n --arg event "$EVENT" '{
  event: $event,
  data: { repo: "notifier" },
  recipient: { attributes: { tier: "oncall" } }
}')

INVALID=$(jq -n --arg event "$EVENT" '{
  event: $event,
  data: { repo: "notifier" },
  recipient: {
    email: "not-an-email",
    phone: "+15551234567",
    attributes: { tier: "oncall" }
  }
}')

note "== no_route (expect 422) =="
show_request POST /v1/notifications "$NOTIFY_TOKEN" -d "$NO_ROUTE"

note ""
note "== recipient_attribute_missing (expect 422) =="
show_request POST /v1/notifications "$NOTIFY_TOKEN" -d "$MISSING"

note ""
note "== invalid_recipient (expect 422) =="
show_request POST /v1/notifications "$NOTIFY_TOKEN" -d "$INVALID"
