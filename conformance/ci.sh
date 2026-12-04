#!/usr/bin/env bash
# The Bazel client of remote-apis-testing against a local FerrisRBE started here; what CI runs.
# Usage: bazel run @ferrisrbe//conformance:ci -- [bazel args...]
set -euo pipefail

module="${BUILD_WORKSPACE_DIRECTORY:?run through bazel run}"
[[ -f $module/conformance/run.sh ]] || module=$module/bazel/rbe
server_bin="$1"
worker_bin="$2"
shift 2
http_port="${FERRIS_LOCAL_HTTP_PORT:-8088}"
state="${FERRIS_LOCAL_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/ferrisrbe-local}"

worker_image="$(bash "$module/conformance/run.sh" worker-image)"

# Job control gives up.sh its own process group, so the server and the podman client stop with it.
set -m
FERRIS_EXTRA_PLATFORM_PROPERTIES=CHROOT \
  FERRIS_LOCAL_WORKER_LABELS=os=linux,arch=arm64,CHROOT=false \
  FERRIS_LOCAL_WORKER_IMAGE="$worker_image" \
  bash "$module/local/up.sh" "$server_bin" "$worker_bin" &
up_pid=$!
set +m

stop() {
  status=$?
  if [[ "$status" -ne 0 && -f "$state/server.log" ]]; then
    tail -50 "$state/server.log" >&2
  fi
  podman rm -f ferrisrbe-local-worker >/dev/null 2>&1 || true
  kill -- "-$up_pid" 2>/dev/null || true
  exit "$status"
}
trap stop EXIT

registered=""
for _ in $(seq 1 240); do
  if curl -fs "http://localhost:$http_port/api/workers" 2>/dev/null | grep -q '"local"'; then
    registered=yes
    break
  fi
  kill -0 "$up_pid" 2>/dev/null || break
  sleep 0.5
done
if [[ -z "$registered" ]]; then
  echo "the local worker did not register" >&2
  exit 1
fi

bash "$module/conformance/run.sh" bazel "$@"
