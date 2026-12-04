#!/usr/bin/env bash
# The BES size cap against the kind cluster of up.sh: RBE_BES_MAX_SIZE_GB (CAP_GB, 0.0015) with
# a pass every RBE_BES_RETENTION_INTERVAL_SECS (5, checked every 30 s) and the archive synced
# every 10 s. Four streams of 6 small builds with BES run against the leader; then both replicas
# must be under the cap with a floor, and import nothing from the archive since. Last, the
# standby gets an empty volume, bootstraps from the archive and must come back under the cap.
# Exits 1 unless every build passes and every check holds.
set -uo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

cap_gb=${CAP_GB:-0.0015}
cap_kb=$(python3 -c "print(int($cap_gb * 1e9 / 1024))")
k set env sts/rbe-cache FERRIS_BES_MAX_SIZE_GB="$cap_gb" FERRIS_BES_RETENTION_INTERVAL_SECS=5 \
  FERRIS_BES_ARCHIVE_SYNC_SECS=10 >/dev/null
k rollout status sts/rbe-cache --timeout=600s >/dev/null
wait_replicas_ready

ws="$state/bescap-ws"
mkdir -p "$ws"
echo 'module(name = "bescap")' >"$ws/MODULE.bazel"
{
  echo 'platform(name = "linux_rbe", exec_properties = {"OSFamily": "linux"})'
  for i in $(seq 0 19); do
    echo "genrule(name = \"g$i\", outs = [\"g$i.txt\"], cmd = \"echo $i > \$@\")"
  done
} >"$ws/BUILD.bazel"

failed=0
for s in 1 2 3 4; do
  (
    cd "$ws" || exit 1
    for _ in $(seq 1 6); do
      bazel --output_base="$state/ob-bescap-$s" build \
        --remote_executor=grpc://127.0.0.1:$LEADER_PORT --remote_cache=grpc://127.0.0.1:$LEADER_PORT \
        --bes_backend=grpc://127.0.0.1:$LEADER_PORT --extra_execution_platforms=//:linux_rbe \
        --noremote_local_fallback --spawn_strategy=remote --genrule_strategy=remote \
        --noremote_accept_cached --remote_retries=20 --build_event_upload_max_retries=8 \
        //... >"$state/bescap-$s.log" 2>&1 || exit 1
      sleep 2
    done
  ) &
done
for job in $(jobs -p); do
  wait "$job" || failed=1
done
log "builds: $([[ $failed == 0 ]] && echo 'all passed' || echo "some FAILED, see $state/bescap-*.log")"

bes_kb() { k exec "$1" -- du -sk /data/bes | cut -f1; }
check_under_cap() {
  local pod=$1 i
  for i in $(seq 1 30); do
    [[ $(bes_kb "$pod") -le $cap_kb ]] && k exec "$pod" -- test -f /data/bes/.retention-floor && return 0
    sleep 5
  done
  log "$pod: $(bes_kb "$pod") KB, over the $cap_kb KB cap or without a floor"
  return 1
}

for pod in rbe-cache-0 rbe-cache-1; do
  check_under_cap "$pod" || failed=1
done
evicted_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
sleep 40
for pod in rbe-cache-0 rbe-cache-1; do
  imported=$(k logs "$pod" --since-time="$evicted_at" | grep -cE 'taken from the archive|archived builds imported')
  log "$pod: $(bes_kb "$pod") KB (cap $cap_kb), floor $(k exec "$pod" -- cat /data/bes/.retention-floor), $imported imports since"
  [[ $imported == 0 ]] || failed=1
done

standby=rbe-cache-0
[[ $(leader) == rbe-cache-0 ]] && standby=rbe-cache-1
k delete pvc "data-$standby" --wait=false >/dev/null
k delete pod "$standby" >/dev/null
wait_replicas_ready
log "$standby on an empty volume: $(k logs "$standby" | grep -o 'BES bootstrap: [0-9]* builds fetched')"
check_under_cap "$standby" || failed=1
log "$standby: $(bes_kb "$standby") KB after its first passes"
exit $failed
