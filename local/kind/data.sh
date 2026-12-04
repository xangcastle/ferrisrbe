#!/usr/bin/env bash
# Data plane scenarios: CAS and ActionCache served by either replica. The
# workload is 40 actions, each reading the same 2000 source files (~4 MB).
#   compare   execution on the leader; cache on the leader, then on the
#             standby; then cache-only rebuilds of each against the other
#             replica. Every build must give 40/40 outputs of its own run.
#   spread    8 cache-only builds through the data Service: how they spread
#             over the replicas (one connection per build)
#   failover  3 builds with the cache on the data Service, killing the
#             replica that serves it 8 s in; each must still pass
#   asset     http_file through --experimental_remote_downloader on one
#             replica and --remote_cache on the other, both ways
#   upload    local execution uploading its results to one replica, then a
#             rebuild against the other: UpdateActionResult validation
# Run ./netem.sh 20 first to give SeaweedFS an S3-like latency.
set -uo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

ws="$state/ws-data"
salt_file="$state/last_salt"

workspace() {
  [[ -f "$ws/src/BUILD.bazel" ]] && return
  mkdir -p "$ws/src"
  echo 'module(name = "data_scenarios")' >"$ws/MODULE.bazel"
  python3 - "$ws/src" <<'EOF'
import random, sys
random.seed(7)
for i in range(2000):
    body = "".join(random.choice("abcdefghij") for _ in range(2000))
    open(f"{sys.argv[1]}/f{i:04d}.txt", "w").write(f"{i:04d} {body}\n")
open(f"{sys.argv[1]}/BUILD.bazel", "w").write(
    'filegroup(name = "all", srcs = glob(["*.txt"]), visibility = ["//visibility:public"])\n')
EOF
}

# build <name> <executor port|-> <cache port> [salt]: one build on a fresh
# output base; the salt makes every action new unless reused.
build() {
  local name=$1 executor=$2 cache=$3 salt=${4:-$RANDOM$RANDOM} ob="$state/ob-$1" started rc i
  {
    echo 'platform(name = "linux_rbe", exec_properties = {"OSFamily": "linux"})'
    for i in $(seq 0 39); do
      echo "genrule(name = \"g$i\", srcs = [\"//src:all\"], outs = [\"g$i.out\"], cmd = \"echo $salt $i > \$@; cat \$(SRCS) >> \$@\")"
    done
  } >"$ws/BUILD.bazel"
  local flags=(${EXTRA:-} --remote_cache=grpc://127.0.0.1:$cache --remote_download_outputs=all
    --jobs=16 --extra_execution_platforms=//:linux_rbe)
  if [[ "$executor" != - ]]; then
    flags+=(--remote_executor=grpc://127.0.0.1:$executor --spawn_strategy=remote
      --genrule_strategy=remote --noremote_local_fallback)
  fi
  started=$(now)
  (cd "$ws" && bazel --output_base="$ob" build "${flags[@]}" //... >"$state/data-$name.log" 2>&1)
  rc=$?
  local took own processes
  took=$(python3 -c "print(f'{$(now) - $started:.1f}')")
  own=$(cd "$ws" && cat bazel-bin/g*.out 2>/dev/null | grep -c "^$salt ")
  processes=$(sed 's/\x1b\[[0-9;]*m//g' "$state/data-$name.log" | grep -oE "[0-9]+ processes: .*" | tail -1)
  (cd "$ws" && bazel --output_base="$ob" shutdown >/dev/null 2>&1)
  chmod -R u+w "$ob" 2>/dev/null
  rm -rf "$ob"
  printf '%-24s rc=%s %6ss outputs=%s/40 | %s\n' "$name" "$rc" "$took" "$own" "$processes"
  echo "$salt" >"$salt_file"
}

compare() {
  local l s on_leader on_standby
  l=$(pod_port "$(leader)")
  s=$(pod_port "$( [[ "$(leader)" == rbe-cache-0 ]] && echo rbe-cache-1 || echo rbe-cache-0)")
  build warmup "$l" "$l" >/dev/null
  build exec-leader-cache-leader "$l" "$l"; on_leader=$(cat "$salt_file")
  build exec-leader-cache-standby "$l" "$s"; on_standby=$(cat "$salt_file")
  build cache-only-standby - "$s" "$on_leader"
  build cache-only-leader - "$l" "$on_standby"
}

# Action Cache updates each replica rejected, by reason.
rejected_updates() {
  local pod rejected
  for pod in rbe-cache-0 rbe-cache-1; do
    rejected=$(replica_get "$pod" /metrics | grep -E '^rbe_action_cache_update_validation_skips_total' | tr '\n' ' ')
    printf '%s rejected updates: %s\n' "$pod" "${rejected:-none}"
  done
}

upload() {
  local salt
  build upload-to-0 - 30095
  salt=$(cat "$salt_file")
  build reuse-from-1 - 30096 "$salt"
  rejected_updates
}

spread() {
  local before after salt
  build seed "$(pod_port "$(leader)")" "$(pod_port "$(leader)")" >/dev/null
  salt=$(cat "$salt_file")
  k patch svc rbe-cache-0 --type=json -p '[{"op":"remove","path":"/spec/selector/statefulset.kubernetes.io~1pod-name"}]' >/dev/null
  for i in $(seq 1 8); do
    before=$(data_requests)
    build "spread-$i" - "$POD_PORT_BASE" "$salt" >/dev/null
    after=$(data_requests)
    python3 - "$before" "$after" "$i" <<'EOF'
import sys
parse = lambda s: dict(kv.split("=") for kv in s.split())
b, a = parse(sys.argv[1]), parse(sys.argv[2])
print(f"build {sys.argv[3]}: " + " ".join(f"{p} +{int(a[p]) - int(b[p])}" for p in sorted(a)))
EOF
  done
  k patch svc rbe-cache-0 --type=merge -p '{"spec":{"selector":{"statefulset.kubernetes.io/pod-name":"rbe-cache-0"}}}' >/dev/null
}

failover() {
  local before after victim i
  k patch svc rbe-cache-0 --type=json -p '[{"op":"remove","path":"/spec/selector/statefulset.kubernetes.io~1pod-name"}]' >/dev/null
  for i in 1 2 3; do
    before=$(data_requests)
    EXTRA="--remote_retries=20 --build_event_upload_max_retries=8" \
      build "failover-$i" "$LEADER_PORT" "$POD_PORT_BASE" >"$state/failover.out" &
    local pid=$!
    sleep "${AT:-8}"
    after=$(data_requests)
    victim=$(python3 - "$before" "$after" <<'EOF'
import sys
parse = lambda s: dict(kv.split("=") for kv in s.split())
b, a = parse(sys.argv[1]), parse(sys.argv[2])
print(max(a, key=lambda p: int(a[p]) - int(b[p])))
EOF
)
    log "leader $(leader); the build's cache is on $victim: deleting it"
    k delete pod "$victim" --wait=false >/dev/null
    wait "$pid"
    cat "$state/failover.out"
    wait_replicas_ready
  done
  k patch svc rbe-cache-0 --type=merge -p '{"spec":{"selector":{"statefulset.kubernetes.io/pod-name":"rbe-cache-0"}}}' >/dev/null
}

asset() {
  local dir="$state/ws-asset" url=https://raw.githubusercontent.com/bazelbuild/bazel/7.4.0/LICENSE sha
  sha=$(curl -sL "$url" | shasum -a 256 | cut -d' ' -f1)
  mkdir -p "$dir"
  cat >"$dir/MODULE.bazel" <<EOF
module(name = "asset_scenario")
http_file = use_repo_rule("@bazel_tools//tools/build_defs/repo:http.bzl", "http_file")
http_file(name = "license", urls = ["$url"], sha256 = "$sha")
EOF
  echo 'genrule(name = "g", srcs = ["@license//file"], outs = ["g.out"], cmd = "wc -c $(SRCS) > $@")' >"$dir/BUILD.bazel"
  local pair downloader cache ob rc
  for pair in "30096 30095" "30095 30096"; do
    read -r downloader cache <<<"$pair"
    ob="$state/ob-asset"
    (cd "$dir" && bazel --output_base="$ob" build --repository_cache= \
      --experimental_remote_downloader=grpc://127.0.0.1:$downloader --remote_cache=grpc://127.0.0.1:$cache \
      --noexperimental_remote_downloader_local_fallback //:g >"$state/asset.log" 2>&1)
    rc=$?
    echo "downloader :$downloader cache :$cache rc=$rc $(sed 's/\x1b\[[0-9;]*m//g' "$state/asset.log" | grep -oE "Missing digest[^ ]*" | head -1)"
    (cd "$dir" && bazel --output_base="$ob" shutdown >/dev/null 2>&1)
    chmod -R u+w "$ob"
    rm -rf "$ob"
  done
}

workspace
case "${1:-}" in
  compare | spread | failover | asset | upload) "$1" ;;
  *) echo "usage: $0 compare|spread|failover|asset|upload" >&2; exit 2 ;;
esac
