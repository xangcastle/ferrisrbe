#!/usr/bin/env bash
# One remote build of 48 actions with BES against the leader, and an event in
# the middle of it.
#   none     no event: the baseline
#   rollout  kubectl rollout restart of the replicas
#   delete   delete the leader's pod
#   crash    kill -9 the leader's process
#   hang     SIGSTOP the leader for HANG seconds (default 15), then SIGCONT
#   warm     fill the standby with 1.2 GiB, so the leader hands over to it
#            (needs FERRIS_KIND_TMPFS=1 ./up.sh)
#   cut      kill -9 the Bazel server: the BES stream ends without
#            BuildFinished and both replicas must close the build as
#            interrupted within ~2 minutes
#   rollout-cut  rollout restart of the replicas, then, once both are Ready,
#            kill -9 the Bazel server: the stream that a new leader took over
#            ends without BuildFinished, and it must close as cut does
#   crash-cut  kill -9 the leader's process and the Bazel server together:
#            the next leader knows the build only from the journal and no
#            stream comes back to it, and it must close as cut does
# AT (default 12) is when the event happens, in seconds after the build starts.
# EXTRA_FLAGS go to the build, e.g. --bes_upload_mode=nowait_for_upload_complete.
set -uo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

event=${1:-none}
at=${AT:-12}
run=$RANDOM$RANDOM
inv=$(uuidgen | tr A-Z a-z)
ws="$state/ws"
ob="$state/ob-scenario"
mkdir -p "$ws"
echo 'module(name = "scenario")' >"$ws/MODULE.bazel"
python3 - "$run" >"$ws/BUILD.bazel" <<'EOF'
import sys
print('platform(name = "linux_rbe", exec_properties = {"OSFamily": "linux"})')
for i in range(48):
    print(f'genrule(name = "r{i}", outs = ["r{i}.txt"], cmd = "sleep 3; echo run{sys.argv[1]} {i} > $@")')
EOF

first_leader=$(leader)
log "leader: $first_leader, event: $event at ${at}s, invocation $inv"
cd "$ws"
(
  bazel --output_base="$ob" build --invocation_id="$inv" \
    --remote_executor=grpc://127.0.0.1:$LEADER_PORT --remote_cache=grpc://127.0.0.1:$LEADER_PORT \
    --bes_backend=grpc://127.0.0.1:$LEADER_PORT --extra_execution_platforms=//:linux_rbe \
    --noremote_local_fallback --spawn_strategy=remote --genrule_strategy=remote --jobs=16 \
    --remote_retries=20 --build_event_upload_max_retries=8 ${EXTRA_FLAGS:-} //... >"$state/scenario.log" 2>&1
  echo "rc=$?" >>"$state/scenario.log"
) &
build=$!
started=$(now)

if [[ "$event" != none ]]; then
  sleep "$at"
  case "$event" in
    rollout) k rollout restart sts/rbe-cache >/dev/null ;;
    delete) k delete pod "$first_leader" --wait=false >/dev/null ;;
    crash) podman exec "$node" kill -9 $(host_pids "$first_leader") ;;
    hang)
      pids=$(host_pids "$first_leader")
      podman exec "$node" kill -STOP $pids
      sleep "${HANG:-15}"
      podman exec "$node" kill -CONT $pids
      ;;
    warm)
      for pod in rbe-cache-0 rbe-cache-1; do
        [[ "$pod" != "$first_leader" ]] &&
          k exec "$pod" -- dd if=/dev/zero of=/data/filler bs=1M count=1200 status=none
      done
      ;;
    cut) kill -9 "$(cat "$ob/server/server.pid.txt")" ;;
    crash-cut)
      podman exec "$node" kill -9 $(host_pids "$first_leader")
      kill -9 "$(cat "$ob/server/server.pid.txt")"
      ;;
    rollout-cut)
      k rollout restart sts/rbe-cache >/dev/null
      k rollout status sts/rbe-cache --timeout=6m >/dev/null
      kill -9 "$(cat "$ob/server/server.pid.txt")"
      ;;
    *) log "unknown event $event"; exit 2 ;;
  esac
  log "$event done"
fi
wait "$build"
elapsed=$(python3 -c "print(round($(now) - $started))")

if [[ "$event" == *cut ]]; then
  for t in 30 90 150 200; do
    sleep $((t - ${prev:-0}))
    prev=$t
    for pod in rbe-cache-0 rbe-cache-1; do
      echo "  t+${t}s $pod: $(replica_get "$pod" "/api/builds/$inv" |
        python3 -c 'import json,sys
try: print(json.load(sys.stdin).get("status"))
except Exception: print("no build")')"
    done
  done
  log "expected: in_progress until ~120 s after the cut, then interrupted on both replicas"
  exit 0
fi

log "bazel $(tail -1 "$state/scenario.log") in ${elapsed}s; leader now: $(leader)"
sed 's/\x1b\[[0-9;]*m//g' "$state/scenario.log" | grep -E "^ERROR|processes:" | head -4
echo "  outputs: $(cat bazel-bin/r*.txt 2>/dev/null |
  awk -v r="run$run" '{print ($1 == r ? "own" : "FOREIGN:" $1)}' | sort | uniq -c | tr '\n' ' ')"
sleep "${SETTLE:-6}"
for pod in rbe-cache-0 rbe-cache-1; do
  echo "  $pod: $(replica_get "$pod" "/api/builds/$inv" |
    python3 -c 'import json,sys
try:
  s = json.load(sys.stdin); print("status=%s actions=%s" % (s.get("status"), s.get("total_actions")))
except Exception: print("no build")') restarts=$(k get pod "$pod" -o jsonpath='{.status.containerStatuses[0].restartCount}')"
done
