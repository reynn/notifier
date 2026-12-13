#!/usr/bin/env bash
# 10 — Inspect the rows behind recent notifications and deliveries.
#
# Usage: ./scripts/10-inspect-db.sh [LIMIT] [-b URL]
#
# Database access uses psql + DATABASE_URL, or the Compose Postgres service.
# -b/--base-url is accepted for consistency but not used here.

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$SCRIPT_DIR/lib.sh"

usage() {
  cat <<EOF
Inspect recent notifications and their deliveries.

Usage: $(script_name) [LIMIT] [options]

  LIMIT    rows per table (default: 20)

$(base_url_help)
EOF
}

parse_common "$@"
if [[ $HELP == 1 ]]; then usage; exit 0; fi

LIMIT="${ARGS[0]:-20}"
case "$LIMIT" in
  ''|*[!0-9]*) die "LIMIT must be a positive integer" ;;
esac
[[ "$LIMIT" -gt 0 ]] || die "LIMIT must be a positive integer"

note "== latest notifications =="
db -c "SELECT id, app_id, event, template_name, template_version, created_at
       FROM notifications
       ORDER BY created_at DESC
       LIMIT $LIMIT"

note ""
note "== deliveries for those notifications =="
db -c "SELECT n.event, d.channel, d.endpoint_id, d.recipient, d.status,
              d.attempt_count, d.last_error
       FROM deliveries d
       JOIN notifications n ON n.id = d.notification_id
       ORDER BY n.created_at DESC, d.channel
       LIMIT $LIMIT"
