#!/usr/bin/env bash
# The in-server autoscaler against the kind cluster of up.sh: the leader sizes the worker
# Deployment from its queue, 4 slots per worker and at most 3 workers. From zero workers, a
# build of 9 actions of 10 s and 3 of 60 s has to bring 3 workers up, drain the idle ones while
# the long actions still run without losing any, and end back at zero.
# Exits 1 unless the build passes, 3 workers came up, no worker was lost and none is left.
set -uo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

scale_down=${SCALE_DOWN:-15}
k patch role rbe-cache-leader --type json -p '[{"op":"add","path":"/rules/-","value":
  {"apiGroups":["apps"],"resources":["deployments/scale"],"resourceNames":["rbe-worker"],"verbs":["get","patch"]}}]' >/dev/null
k set env sts/rbe-cache FERRIS_AUTOSCALE_DEPLOYMENT=rbe-worker FERRIS_AUTOSCALE_SLOTS_PER_WORKER=4 \
  FERRIS_AUTOSCALE_MAX_WORKERS=3 FERRIS_AUTOSCALE_SCALE_DOWN_SECS="$scale_down" FERRIS_AUTOSCALE_INTERVAL_MS=1000 >/dev/null
k rollout status sts/rbe-cache --timeout=600s >/dev/null
wait_replicas_ready
replicas() { k get deploy rbe-worker -o jsonpath='{.spec.replicas}'; }
wait_replicas() {
  local want=$1 i
  for i in $(seq 1 180); do
    [[ $(replicas) == "$want" ]] && return 0
    sleep 1
  done
  return 1
}
wait_replicas 0 || { log "the idle workers never went to zero"; exit 1; }
log "leader $(leader): no workers"

ws="$state/autoscale-ws"
mkdir -p "$ws"
echo 'module(name = "autoscale")' >"$ws/MODULE.bazel"
run=$RANDOM$RANDOM
{
  echo 'platform(name = "linux_rbe", exec_properties = {"OSFamily": "linux"})'
  for i in $(seq 0 11); do
    secs=$((i < 9 ? 10 : 60))
    echo "genrule(name = \"a$i\", outs = [\"a$i.txt\"], cmd = \"sleep $secs; echo $run $i > \$@\")"
  done
} >"$ws/BUILD.bazel"
(cd "$ws" && bazel --output_base="$state/ob-autoscale" build --nobuild //... >/dev/null 2>&1)

since=$(date -u +%Y-%m-%dT%H:%M:%SZ)
(while sleep 1; do echo "$(date +%s) $(replicas)"; done) >"$state/autoscale-replicas" &
sampler=$!
started=$(now)
(cd "$ws" && bazel --output_base="$state/ob-autoscale" build \
  --remote_executor=grpc://127.0.0.1:$LEADER_PORT --remote_cache=grpc://127.0.0.1:$LEADER_PORT \
  --extra_execution_platforms=//:linux_rbe --noremote_local_fallback --spawn_strategy=remote \
  --genrule_strategy=remote --jobs=12 --remote_retries=20 //... >"$state/autoscale.log" 2>&1)
status=$?
built=$(python3 -c "print(round($(now) - $started))")
wait_replicas 0
ended=$(python3 -c "print(round($(now) - $started))")
kill "$sampler"
wait "$sampler" 2>/dev/null

peak=$(awk '{print $2}' "$state/autoscale-replicas" | sort -n | tail -1)
lost=$(k logs "$(leader)" --since-time="$since" | grep -c "Worker .* lost" || true)
k logs "$(leader)" --since-time="$since" | grep "autoscaler:" | sed 's/^.*autoscaler: /  /'
log "build exit $status in ${built}s (ideal 60s plus start-up), peak $peak workers, $lost workers lost, zero workers ${ended}s after the start"
[[ $status == 0 && $peak == 3 && $lost == 0 && $(replicas) == 0 ]]
