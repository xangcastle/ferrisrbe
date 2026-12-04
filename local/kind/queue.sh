#!/usr/bin/env bash
# What a leader change costs the executions it holds: N actions of D seconds on
# the worker's 4 slots, an event AT seconds in, and how many ran twice.
#   none | rollout | delete | crash   (as in scenario.sh)
# LATE=1 also starts a build of 4 actions of 5 s 12 s after the event (or
# after AT with none, as the control), to measure how long a build that
# arrives during the handover waits.
set -uo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

event=${1:-none}
n=${N:-8}
d=${D:-60}
at=${AT:-50}

workspace() {
  local ws=$1 prefix=$2 count=$3 secs=$4
  mkdir -p "$ws"
  echo "module(name = \"$prefix\")" >"$ws/MODULE.bazel"
  python3 - "$prefix" "$count" "$secs" "$run" >"$ws/BUILD.bazel" <<'EOF'
import sys
prefix, count, secs, run = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4]
print('platform(name = "linux_rbe", exec_properties = {"OSFamily": "linux"})')
for i in range(count):
    print(f'genrule(name = "{prefix}{i}", outs = ["{prefix}{i}.txt"], cmd = "echo {prefix}{i} >> /tmp/starts-{run}; sleep {secs}; echo {run} {i} > $@")')
EOF
}

remote_build() {
  local ws=$1 ob=$2 out=$3 jobs=$4
  (cd "$ws" && bazel --output_base="$ob" build \
    --remote_executor=grpc://127.0.0.1:$LEADER_PORT --remote_cache=grpc://127.0.0.1:$LEADER_PORT \
    --extra_execution_platforms=//:linux_rbe --noremote_local_fallback --spawn_strategy=remote \
    --genrule_strategy=remote --jobs="$jobs" --remote_retries=20 //... >"$out" 2>&1)
}

# Actions share the worker container's /tmp: each start appends a line there.
run=$RANDOM$RANDOM
workspace "$state/queue-ws" q "$n" "$d"
workspace "$state/queue-late-ws" late 4 5
# Analysis outside the measured window.
(cd "$state/queue-late-ws" && bazel --output_base="$state/ob-queue-late" build --nobuild //... >/dev/null 2>&1)

first_leader=$(leader)
log "leader: $first_leader, $n actions of ${d}s, event: $event at ${at}s"
remote_build "$state/queue-ws" "$state/ob-queue" "$state/queue.log" "$n" &
build=$!
started=$(now)

sleep "$at"
case "$event" in
  none) ;;
  rollout) k rollout restart sts/rbe-cache >/dev/null ;;
  delete) k delete pod "$first_leader" --wait=false >/dev/null ;;
  crash) podman exec "$node" kill -9 $(host_pids "$first_leader") ;;
  *) log "unknown event $event"; exit 2 ;;
esac
log "$event at ${at}s"
if [[ "${LATE:-0}" == 1 ]]; then
  sleep 12
  late_started=$(now)
  remote_build "$state/queue-late-ws" "$state/ob-queue-late" "$state/queue-late.log" 4
  log "late build: rc=$? in $(python3 -c "print(round($(now) - $late_started))")s (alone ~6 s)"
fi

wait "$build"
rc=$?
elapsed=$(python3 -c "print(round($(now) - $started))")
executions=$(k exec deploy/rbe-worker -- sh -c "grep -c ^q /tmp/starts-$run 2>/dev/null" | tr -d ' ')
log "rc=$rc in ${elapsed}s; $executions executions for $n actions ($((executions - n)) ran again); leader now: $(leader)"
