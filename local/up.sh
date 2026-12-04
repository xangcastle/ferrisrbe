#!/usr/bin/env bash
# A local FerrisRBE: the server on this machine and a Linux worker in podman.
# Usage: bazel run --noenable_platform_specific_config @ferrisrbe//local:up   (Ctrl-C stops both; the flag keeps build:macos's Apple cc toolchain, which drops ring's C objects, off a Mac server)
set -euo pipefail

server_bin="$(realpath "$1")"
worker_bin="$(realpath "$2")"
# Without a bwrap (conformance/ci.sh passes none) the actions run unsandboxed.
bwrap_bin="${3:+$(realpath "$3")}"

state="${FERRIS_LOCAL_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/ferrisrbe-local}"
grpc_port="${FERRIS_LOCAL_GRPC_PORT:-9094}"
http_port="${FERRIS_LOCAL_HTTP_PORT:-8088}"
slots="${FERRIS_LOCAL_SLOTS:-16}"
container="ferrisrbe-local-worker"
volume="ferrisrbe-local-workspace"

# A podman machine VM reaches the host by name; native podman shares the host network instead.
if [[ "$(podman info --format '{{.Host.ServiceIsRemote}}')" == true ]]; then
  server_host=host.containers.internal
  network=()
else
  server_host=localhost
  network=(--network=host)
fi

# No seccomp profile and no SELinux label, as an EKS pod runs: bwrap and cgroup delegation need that.
security=(--security-opt seccomp=unconfined --security-opt label=disable)
memory=()
[[ -n "${FERRIS_LOCAL_MEMORY:-}" ]] && memory=(--memory "$FERRIS_LOCAL_MEMORY")

mkdir -p "$state/server" "$state/bin"
# podman mounts real files only; the runfiles entry is a symlink into the output base.
cp -f "$worker_bin" "$state/bin/worker"
sandbox=(-e FERRIS_WORKER_SANDBOX=off)
if [[ -n "$bwrap_bin" ]]; then
  cp -f "$bwrap_bin" "$state/bin/bwrap"
  sandbox=(-v "$state/bin/bwrap:/usr/local/bin/bwrap:ro,z" -e FERRIS_WORKER_SANDBOX="${FERRIS_LOCAL_SANDBOX:-bwrap}")
fi

stop() {
  podman rm -f "$container" >/dev/null 2>&1 || true
  [[ -n "${server_pid:-}" ]] && kill "$server_pid" 2>/dev/null || true
}
trap stop EXIT

env RUST_LOG="${RUST_LOG:-info,rbe_server::server::byte_stream=warn}" \
  FERRIS_BIND_ADDRESS=0.0.0.0 FERRIS_PORT="$grpc_port" FERRIS_HTTP_PORT="$http_port" \
  FERRIS_CACHE_DIR="$state/server" FERRIS_BES_DATA_DIR="$state/server/bes" \
  "$server_bin" >"$state/server.log" 2>&1 &
server_pid=$!

for _ in $(seq 1 120); do
  curl -fs "http://localhost:$http_port/readyz" >/dev/null 2>&1 && break
  kill -0 "$server_pid" 2>/dev/null || { tail -20 "$state/server.log"; exit 1; }
  sleep 0.5
done
echo "server: grpc://localhost:$grpc_port, http://localhost:$http_port (log: $state/server.log)"

# Every run starts with an empty blob cache, like a freshly scheduled worker.
podman rm -f "$container" >/dev/null 2>&1 || true
podman volume rm -f "$volume" >/dev/null 2>&1 || true
podman volume create "$volume" >/dev/null

echo "worker: $slots slots in podman ($container); build with --config=rbe-local from the monorepo root"
podman run --name "$container" --rm ${network[@]+"${network[@]}"} "${security[@]}" ${memory[@]+"${memory[@]}"} \
  -v "$state/bin:/app:ro,z" -v "$volume:/workspace" "${sandbox[@]}" \
  -e RUST_LOG="${RUST_LOG:-info}" -e FERRIS_WORKER_ID=local \
  -e FERRIS_SERVER_ENDPOINT="http://$server_host:$grpc_port" \
  -e FERRIS_CAS_ENDPOINT="http://$server_host:$grpc_port" \
  -e FERRIS_MAX_CONCURRENT="$slots" -e FERRIS_MAX_CONCURRENT_DOWNLOADS=32 \
  -e FERRIS_WORKDIR=/workspace -e FERRIS_WORKER_LABELS="${FERRIS_LOCAL_WORKER_LABELS:-os=linux,arch=arm64}" \
  -e FERRIS_WORKER_CACHE_MAX_GB="${FERRIS_LOCAL_CACHE_GB:-40}" \
  -e FERRIS_WORKER_NETWORK="${FERRIS_LOCAL_NETWORK:-on}" \
  -e FERRIS_WORKER_CGROUPS="${FERRIS_LOCAL_CGROUPS:-auto}" \
  "${FERRIS_LOCAL_WORKER_IMAGE:-docker.io/library/debian:bookworm-slim}" /app/worker
