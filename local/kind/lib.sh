# Shared by the kind scripts: paths, the cluster's kubeconfig and small helpers.
# shellcheck shell=bash

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$here/../workspace.sh"
repo=$ferris_workspace
# Built on this machine; build:macos's Apple cc toolchain leaves ring's C objects out of the link.
bzl() { (cd "$repo" && COSMOS_REMOTE=off bazel "$1" --noenable_platform_specific_config "${@:2}"); }
state="${FERRIS_KIND_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/ferrisrbe-kind}"
cluster="${FERRIS_KIND_CLUSTER:-ferris}"
node="$cluster-control-plane"
mkdir -p "$state"

export KUBECONFIG="$state/kubeconfig"
export KIND_EXPERIMENTAL_PROVIDER=podman
# A CONTAINERS_CONF from bazel_env points podman at a file of another checkout.
unset CONTAINERS_CONF

LEADER_PORT=30094
POD_PORT_BASE=30095

log() { echo "[$(date +%H:%M:%S)] $*"; }
k() { kubectl -n ferris "$@"; }
leader() { k get pods -l app=rbe-cache,role=leader -o jsonpath='{.items[0].metadata.name}' 2>/dev/null; }
pod_port() { echo $((POD_PORT_BASE + ${1##*-})); }
now() { python3 -c 'import time; print(time.time())'; }

# The HTTP API of one replica, through a short-lived port-forward.
replica_get() {
  local pod=$1 route=$2 port=$((18300 + ${1##*-})) pf
  kubectl -n ferris port-forward "pod/$pod" "$port:8080" >/dev/null 2>&1 &
  pf=$!
  sleep 1.2
  curl -s "localhost:$port$route"
  kill "$pf" 2>/dev/null
  wait "$pf" 2>/dev/null || true
}

# CAS, ByteStream and ActionCache requests each replica has served.
data_requests() {
  local pod
  for pod in rbe-cache-0 rbe-cache-1; do
    printf '%s=%s ' "$pod" "$(replica_get "$pod" /metrics |
      grep -E '^rbe_grpc_requests_total\{.*service="(cas|byte_stream|action_cache)"' |
      awk '{s+=$2} END {print s+0}')"
  done
  echo
}

wait_replicas_ready() {
  local i
  for i in $(seq 1 120); do
    [[ "$(k get pods -l app=rbe-cache --no-headers 2>/dev/null | grep -c ' 1/1 ')" == 2 ]] && return 0
    sleep 3
  done
  log "replicas not ready after 6 minutes"
  return 1
}

# Host PIDs of the rbe-cache container of a pod, as the kind node sees them.
host_pids() {
  podman exec "$node" sh -c "for c in \$(crictl ps -q --label io.kubernetes.pod.name=$1 --label io.kubernetes.container.name=rbe-cache); do crictl inspect -o go-template --template '{{.info.pid}}' \$c; done"
}
