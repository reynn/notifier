#!/usr/bin/env bash
# 06 — Create and activate a new immutable template version.
#
# Usage: NOTIFIER_ADMIN_TOKEN=... ./scripts/06-put-template.sh [NAME] [-b URL]
#
# Body content is parameterized through environment variables:
#   SUBJECT        email subject template   (empty disables)
#   DEFAULT_BODY   fallback body template
#   DISCORD_BODY   Discord override         (empty disables)
#   SMS_BODY       SMS override             (empty disables)
#   ACTIVATE       true/false (default true)

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$SCRIPT_DIR/lib.sh"
need_curl
need_json

usage() {
  cat <<EOF
Create and (by default) activate the next template version.

Usage: $(script_name) [NAME] [options]

  NAME    template name (default: deploy_finished)

Environment:
  SUBJECT, DEFAULT_BODY, DISCORD_BODY, SMS_BODY, ACTIVATE

$(base_url_help)
EOF
}

parse_common "$@"
if [[ $HELP == 1 ]]; then usage; exit 0; fi
require_admin

NAME="${ARGS[0]:-deploy_finished}"
# Use +x so an explicitly empty variable disables a field; the template
# defaults contain "}}" which cannot live inside a ${VAR-default} expansion.
if [[ -z "${SUBJECT+x}" ]]; then SUBJECT='Deploy finished: {{ data.service }}'; fi
if [[ -z "${DEFAULT_BODY+x}" ]]; then DEFAULT_BODY='{{ data.service }} deployed to {{ data.env }} in {{ data.duration }}s'; fi
if [[ -z "${DISCORD_BODY+x}" ]]; then DISCORD_BODY=':rocket: **{{ data.service }}** -> {{ data.env }} ({{ data.duration }}s)'; fi
if [[ -z "${SMS_BODY+x}" ]]; then SMS_BODY='{{ data.service }} deployed to {{ data.env }}'; fi
ACTIVATE="${ACTIVATE:-true}"

case "$ACTIVATE" in
  true|false) ;;
  *) die "ACTIVATE must be true or false" ;;
esac

BODY=$(jq -n \
  --arg subject "$SUBJECT" \
  --arg body "$DEFAULT_BODY" \
  --arg discord "$DISCORD_BODY" \
  --arg sms "$SMS_BODY" \
  --argjson activate "$ACTIVATE" '
  { default_body: $body, activate: $activate }
  + (if $subject == "" then {} else { subject: $subject } end)
  + (if $discord == "" and $sms == "" then {}
     else {
       channel_bodies: (
         {}
         + (if $discord == "" then {} else { discord: $discord } end)
         + (if $sms == "" then {} else { sms: $sms } end)
       )
     }
     end)
')

note "== put template '$NAME' =="
show_request PUT "/v1/templates/$NAME" "$ADMIN_TOKEN" -d "$BODY"

note ""
note "== current template '$NAME' =="
show_request GET "/v1/templates/$NAME" "$ADMIN_TOKEN"
