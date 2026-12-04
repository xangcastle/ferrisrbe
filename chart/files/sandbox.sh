#!/bin/bash
set -euo pipefail
uid=$(id -u "$FERRIS_JOB_USER")
gid=$(id -g "$FERRIS_JOB_USER")
install -d -o "$uid" -g "$gid" "$HOME" "${FERRIS_CACHE:-$HOME/.cache}"
"${FERRIS_RUNNER:-ferris-runner}" job-warm sandbox || echo "ferris: no generation for $JOB_NAME, the sandbox starts cold"
exec setpriv --reuid="$uid" --regid="$gid" --clear-groups --inh-caps=-all --bounding-set=-all --no-new-privs \
  /bin/bash /opt/ferris-sandbox/sandbox-user.sh "$@"
