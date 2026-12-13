#!/usr/bin/env bash
# Shared helpers for the Notifier example scripts.
#
# Every example accepts `-b/--base-url URL` (or `BASE_URL`) so it can target a
# local process, the Compose stack, or a remote deployment.
#
# Required environment:
#   NOTIFIER_API_TOKEN    notify-scope token   (01, 02, 03, 04, 05, 09)
#   NOTIFIER_ADMIN_TOKEN  admin-scope token    (06, 07)
#   DATABASE_URL          Postgres URL         (08, 10, only when using psql)
#
# The Compose stack uses:
#   BASE_URL=http://127.0.0.1:8080
#   NOTIFIER_API_TOKEN=dev-notify-token
#   NOTIFIER_ADMIN_TOKEN=dev-admin-token

set -euo pipefail

BASE_URL="${BASE_URL:-http://127.0.0.1:8080}"
NOTIFY_TOKEN="${NOTIFIER_API_TOKEN:-}"
ADMIN_TOKEN="${NOTIFIER_ADMIN_TOKEN:-}"
ARGS=()
HELP=0

die() { printf 'error: %s\n' "$*" >&2; exit 1; }
note() { printf '%s\n' "$*" >&2; }

need_curl() { command -v curl >/dev/null 2>&1 || die "curl is required"; }
need_json() { command -v jq >/dev/null 2>&1 || die "jq is required"; }

require_notify() {
  [[ -n "$NOTIFY_TOKEN" ]] || die "set NOTIFIER_API_TOKEN to a notify-scope token"
}

require_admin() {
  [[ -n "$ADMIN_TOKEN" ]] || die "set NOTIFIER_ADMIN_TOKEN to an admin-scope token"
}

# Parse the options every script shares. Everything else is left in ARGS.
parse_common() {
  while (($#)); do
    case "$1" in
      -b|--base-url)
        [[ $# -ge 2 ]] || die "--base-url requires a value"
        BASE_URL="$2"
        shift 2
        ;;
      -h|--help)
        HELP=1
        shift
        ;;
      --)
        shift
        ARGS+=("$@")
        break
        ;;
      *)
        ARGS+=("$1")
        shift
        ;;
    esac
  done
}

base_url_help() {
  printf '  -b, --base-url URL   API base URL (env BASE_URL, default %s)\n' \
    "${BASE_URL:-http://127.0.0.1:8080}"
}

# api METHOD PATH TOKEN [curl args...] — authenticated JSON request.
api() {
  local method=$1 path=$2 token=$3
  shift 3
  curl -sS -X "$method" "$BASE_URL$path" \
    -H "Authorization: Bearer $token" \
    -H "Content-Type: application/json" \
    "$@"
}

# show_request METHOD PATH TOKEN [curl args...] — prints status then pretty body.
show_request() {
  local method=$1 path=$2 token=$3
  shift 3
  local tmp status
  tmp=$(mktemp)
  status=$(curl -sS -o "$tmp" -w '%{http_code}' -X "$method" "$BASE_URL$path" \
    -H "Authorization: Bearer $token" \
    -H "Content-Type: application/json" \
    "$@")
  printf 'HTTP %s\n' "$status"
  if command -v jq >/dev/null 2>&1 && jq -e . "$tmp" >/dev/null 2>&1; then
    jq . "$tmp"
  else
    cat "$tmp"
  fi
  rm -f "$tmp"
}

# status_code METHOD PATH TOKEN [curl args...] — prints just the HTTP status.
status_code() {
  local method=$1 path=$2 token=$3
  shift 3
  curl -sS -o /dev/null -w '%{http_code}' -X "$method" "$BASE_URL$path" \
    -H "Authorization: Bearer $token" \
    -H "Content-Type: application/json" \
    "$@"
}

# db [psql args...] — uses a local psql when DATABASE_URL is set, otherwise the
# Compose Postgres service. Keeps the database examples working either way.
db() {
  if command -v psql >/dev/null 2>&1 && [[ -n "${DATABASE_URL:-}" ]]; then
    psql "$DATABASE_URL" "$@"
    return
  fi

  if command -v docker >/dev/null 2>&1 \
    && docker compose ps --status running --services 2>/dev/null | grep -qx postgres; then
    docker compose exec -T postgres \
      psql -U "${POSTGRES_USER:-notifier}" -d "${POSTGRES_DB:-notifier}" "$@"
    return
  fi

  die "need DATABASE_URL + psql, or a running docker compose postgres service"
}

# Command names for the scripts' usage output.
script_name() { basename "$0"; }
