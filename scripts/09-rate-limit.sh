#!/usr/bin/env bash
# 09 — Exercise the per-app rate limiter and show Retry-After.
#
# Usage: NOTIFIER_API_TOKEN=... ./scripts/09-rate-limit.sh [COUNT] [-b URL]
#
# The defaults (600/minute, burst 100) rarely trip. Lower [rate_limit] in the
# config to a burst of 2-3 and restart the API to see 429s. Every app has its
# own bucket, and each replica keeps its own counters.

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$SCRIPT_DIR/lib.sh"
need_curl

usage() {
  cat <<EOF
Call the API repeatedly and print status + Retry-After.

Usage: $(script_name) [COUNT] [options]

  COUNT    number of requests (default: 6)

$(base_url_help)
EOF
}

parse_common "$@"
if [[ $HELP == 1 ]]; then usage; exit 0; fi
require_notify

COUNT="${ARGS[0]:-6}"
case "$COUNT" in
  ''|*[!0-9]*) die "COUNT must be a positive integer" ;;
esac
[[ "$COUNT" -gt 0 ]] || die "COUNT must be a positive integer"

# A syntactically valid but nonexistent id keeps the loop side-effect free.
PATH_PART="/v1/notifications/00000000-0000-0000-0000-000000000000"

note "bursting $COUNT requests against $BASE_URL$PATH_PART"
i=1
while [[ "$i" -le "$COUNT" ]]; do
  curl -sS -o /dev/null \
    -w "request $i: HTTP %{http_code} retry-after=%header{retry-after}\n" \
    -H "Authorization: Bearer $NOTIFY_TOKEN" \
    "$BASE_URL$PATH_PART"
  i=$((i + 1))
done
