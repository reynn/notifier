#!/usr/bin/env bash
# 07 — Replace the active routing rule set for an event.
#
# Usage: NOTIFIER_ADMIN_TOKEN=... ./scripts/07-put-rules.sh [EVENT] [-b URL]
#
# Rule endpoints are parameterized through environment variables:
#   TIER              attribute value for the on-call rule (default: oncall)
#   DISCORD_ENDPOINT  (default: ops-alerts)
#   EMAIL_ENDPOINT    (default: smtp-default)
#   EMAIL_TO          (default: recipient.email)
#   WEBHOOK_ENDPOINT  (default: crm-sync)

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$SCRIPT_DIR/lib.sh"
need_curl
need_json

usage() {
  cat <<EOF
Replace the active routing rule set for one event.

Usage: $(script_name) [EVENT] [options]

  EVENT    event name (default: deploy_finished)

Environment:
  TIER, DISCORD_ENDPOINT, EMAIL_ENDPOINT, EMAIL_TO, WEBHOOK_ENDPOINT

$(base_url_help)
EOF
}

parse_common "$@"
if [[ $HELP == 1 ]]; then usage; exit 0; fi
require_admin

EVENT="${ARGS[0]:-deploy_finished}"
TIER="${TIER:-oncall}"
DISCORD_ENDPOINT="${DISCORD_ENDPOINT:-ops-alerts}"
EMAIL_ENDPOINT="${EMAIL_ENDPOINT:-smtp-default}"
EMAIL_TO="${EMAIL_TO:-recipient.email}"
WEBHOOK_ENDPOINT="${WEBHOOK_ENDPOINT:-crm-sync}"

BODY=$(jq -n \
  --arg tier "$TIER" \
  --arg discord "$DISCORD_ENDPOINT" \
  --arg email "$EMAIL_ENDPOINT" \
  --arg email_to "$EMAIL_TO" \
  --arg webhook "$WEBHOOK_ENDPOINT" '
  {
    rules: [
      {
        priority: 10,
        match: { recipient: { attributes: { tier: $tier } } },
        actions: [
          { channel: "discord", endpoint: $discord },
          { channel: "email", endpoint: $email, to: $email_to }
        ]
      },
      {
        priority: 100,
        match: {},
        actions: [
          { channel: "discord", endpoint: $discord },
          { channel: "webhook", endpoint: $webhook }
        ]
      }
    ]
  }
')

note "== replace rules for '$EVENT' =="
show_request PUT "/v1/routing-rules/$EVENT" "$ADMIN_TOKEN" -d "$BODY"

note ""
note "== active rules for '$EVENT' =="
show_request GET "/v1/routing-rules/$EVENT" "$ADMIN_TOKEN"
