#!/usr/bin/env bash
# Log out of the EQAM-420B web UI: gives the login's place back.
# Usage: tools/eqam_logout.sh [sid]   (default: $EQAM_SID from eqam_login.sh)
# The box admits four Guest logins at a time and keeps each for 15 minutes of idle time, so
# a session that is not logged out can leave the server's supervisor without one.
set -euo pipefail
host=${EQAM_HOST:-10.42.0.184}
sid=${1:-${EQAM_SID:?no session id}}
case "$sid" in *[!0-9]*) echo "not a session id" >&2; exit 2;; esac
# The id goes to curl on stdin, not on its command line.
printf 'url = "http://%s/cgi-bin/status.cgi?logout=1&session_id=%s"\n' "$host" "$sid" \
  | curl -sS --max-time 30 -o /dev/null -K -
[ -n "${EQAM_JAR:-}" ] && rm -f "$EQAM_JAR"
echo "logged out" >&2
