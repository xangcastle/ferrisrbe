#!/bin/bash
# Runs inside warm.sh's container like inside.sh: a foreign repository is warmed at the commit COMMITS before its head, and for that commit
# and each one up to the head a resumed server and a fresh one build TARGETS for real, with the same actions or it fails. It says how many
# packages the resumed one loads. Needs DEPTH=COMMITS+1 in measure.sh. The repository's own code runs as podman. Paths under /e2e are on the VM's disk, so overlays can have an upper layer there.
set -euo pipefail
export PATH=/opt/ferris:$PATH
# Where bazelisk keeps its downloads: measure.sh left Bazel there, and it stays out of the cache the producer replaces.
export BAZELISK_HOME=/home/podman/.cache/bazelisk
e=/e2e
cache=$e/cache
root=$cache/bazel/_bazel_podman
ws=$cache/builds/foreign
repo=$e/repo
grpc=19194
http=18188
id=$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')
F=$e/ferris/producer-$id
pod=foreign-$id
mkdir -p "$e/server" "$e/central" "$e/node" "$e/metrics" "$root"
chown -R 1000:1000 "$cache"
cleanup() {
  status=$?
  cd /
  [[ -n ${server_pid:-} ]] && kill "$server_pid" 2> /dev/null || true
  snapshot volume destroy --dir "$F" --pool "ferris-pool-$id" --device "ferris-snap-$id" --device "ferris-work-$id" 2> /dev/null || true
  ((status == 0)) || tail -30 "$e/server.log" 2> /dev/null || true
}
trap cleanup EXIT

env RUST_LOG=warn FERRIS_BIND_ADDRESS=127.0.0.1 FERRIS_PORT=$grpc FERRIS_HTTP_PORT=$http FERRIS_CACHE_DIR="$e/server" \
  FERRIS_BES_DATA_DIR="$e/server/bes" server > "$e/server.log" 2>&1 &
server_pid=$!
for _ in $(seq 120); do curl -fs "http://127.0.0.1:$http/api/workers" > /dev/null && break || sleep 0.5; done

# The producer clones from a bare repository; its path is the profile's repository name.
git config --global --add safe.directory '*'
git clone -q --bare /src "$repo.git"
mapfile -t commits < <(git -C /src -c safe.directory="*" rev-list --first-parent --reverse -n $((COMMITS + 1)) HEAD)
((${#commits[@]} == COMMITS + 1)) || { echo "measure.sh with DEPTH=$((COMMITS + 1)) first"; exit 1; }
git --git-dir="$repo.git" update-ref refs/heads/main "${commits[0]}"
git --git-dir="$repo.git" symbolic-ref HEAD refs/heads/main
# A repository without a lock file asks the registry again on every new output base, which a closed network cannot answer: the one Bazel
# wrote while measure.sh fetched goes in as a commit of the harness, and a tracked one is left as it is.
if [[ -f /src/MODULE.bazel.lock ]] && ! git --git-dir="$repo.git" cat-file -e HEAD:MODULE.bazel.lock 2> /dev/null; then
  git clone -q "$repo.git" "$e/lock"
  cp /src/MODULE.bazel.lock "$e/lock/"
  (cd "$e/lock" && git add -f MODULE.bazel.lock && git -c user.name=harness -c user.email=harness@local commit -qm lock && git push -q origin HEAD:main)
  rm -rf "$e/lock"
  echo "the harness added MODULE.bazel.lock"
fi
chown -R 1000:1000 "$repo.git"

as_job() { runuser -u podman -- env HOME=/home/podman BAZELISK_HOME="$BAZELISK_HOME" USE_BAZEL_VERSION="$USE_BAZEL_VERSION" "$@"; }
startup=(--output_user_root="$root" --output_base="$root/build" --host_jvm_args=-XX:-UsePerfData --host_jvm_args=-Xmx$HEAP)
common=(--repository_cache=/home/podman/rc --nobuild --keep_going)
as_job git clone -q "$repo.git" "$ws"
for build in 1 2 3 4 5; do
  (cd "$ws" && as_job bazel "${startup[@]}" build "${common[@]}" --bes_backend=grpc://127.0.0.1:$grpc \
    --build_metadata=JOB_NAME=e2e --build_metadata=REPO_URL="$repo" $TARGETS > "$e/build-$build.log" 2>&1) || true
done
grep -aE 'Analyzed|ERROR' "$e/build-1.log" | tail -2
cold_seconds=$(sed -n 's/.*Elapsed time: \([0-9.]*\)s.*/\1/p' "$e/build-1.log" | tail -1)
(cd "$ws" && as_job bazel "${startup[@]}" shutdown) || true
curl -fs "http://127.0.0.1:$http/api/warm-profiles" | jq -c '[.profiles[] | {id, command, bazel}]'
rm -rf "${cache:?}"/*

once() {
  env POD_NAME="$pod" FERRIS_DIR="$e/ferris" FERRIS_CACHE="$cache" FERRIS_SCRATCH="$F/scratch" FERRIS_METRICS_DIR="$e/metrics" \
    FERRIS_API_URL="http://127.0.0.1:$http" FERRIS_ORIGINS="$repo" FERRIS_BES_BACKEND="grpc://127.0.0.1:$grpc" \
    FERRIS_IDLE_GC_SECONDS=2 FERRIS_POOL_SIZE=$POOL FERRIS_ENDPOINT="http://127.0.0.1:$grpc" \
    unshare --pid --fork --mount --mount-proc snapshot produce --once > "$e/once.log" 2>&1 || {
    tail -60 "$e/once.log"
    exit 1
  }
}
once
grep -aE 'warming|warmed|dumped|published|pushed image' "$e/once.log" | tail -4
env FERRIS_DIR="$e/node" FERRIS_CACHE="$cache" FERRIS_SCRATCH="$e/prefetch" FERRIS_CENTRAL_DIR="$e/central" \
  FERRIS_API_URL="http://127.0.0.1:$http" FERRIS_ENDPOINT="http://127.0.0.1:$grpc" CI_PROJECT_URL="$repo" \
  unshare --mount snapshot prefetch e2e > "$e/prefetch.log" 2>&1 || { tail -30 "$e/prefetch.log"; exit 1; }
grep -aE 'ferris: ' "$e/prefetch.log" | tail -2

options=(--repository_cache=/home/podman/rc --keep_going --noremote_accept_cached)
unprivileged="setpriv --reuid=1000 --regid=1000 --clear-groups --inh-caps=-all --bounding-set=-all --no-new-privs env HOME=/home/podman"
bazel_run="BAZELISK_HOME=$BAZELISK_HOME USE_BAZEL_VERSION=$USE_BAZEL_VERSION bazel ${startup[*]} build ${options[*]}"
# What an action is: its command, environment and inputs; and what it produced.
summary() {
  jq -c '{m: .mnemonic, c: .commandArgs, e: .environmentVariables, i: [(.inputs // [])[] | [.path, .digest.hash]]}' "$1" | sort | sha256sum | cut -d' ' -f1
}
outputs() { jq -c '[(.actualOutputs // [])[] | [.path, .digest.hash]] | sort' "$1" | sort | sha256sum | cut -d' ' -f1; }
mkdir -p "$e/logs"
chown 1000:1000 "$e/logs"
failed=0
for n in "${!commits[@]}"; do
  commit=${commits[$n]}
  rm -rf "$e/job"
  unshare --pid --fork --mount --mount-proc bash -euo pipefail -c "
    export FERRIS_DIR=$e/node FERRIS_CACHE=$cache FERRIS_SCRATCH=$e/job FERRIS_METRICS_DIR=$e/metrics FERRIS_CENTRAL_DIR=$e/central
    export FERRIS_API_URL=http://127.0.0.1:$http FERRIS_ENDPOINT=http://127.0.0.1:$grpc CI_JOB_NAME=e2e CI_PROJECT_URL=$repo
    snapshot job-warm build 2> $e/job-warm.log || { cat $e/job-warm.log; exit 1; }
    cd \$(cat $e/job/workspace)
    runuser -u podman -- git -c safe.directory='*' fetch -q /src $commit
    runuser -u podman -- git checkout -q $commit
    [[ ! -f /src/MODULE.bazel.lock || -f MODULE.bazel.lock ]] || runuser -u podman -- cp /src/MODULE.bazel.lock .
    $unprivileged env $bazel_run --execution_log_json_file=$e/logs/warm-$n.json $TARGETS" > "$e/logs/warm-$n.log" 2>&1 || true
  mkdir -p "$e/fresh-$n"
  unshare --pid --fork --mount --mount-proc bash -euo pipefail -c "
    mount --bind $e/fresh-$n $cache
    mkdir -p $root && chown -R 1000:1000 $cache
    runuser -u podman -- git clone -q /src $ws && cd $ws && runuser -u podman -- git checkout -q -f $commit
    [[ ! -f /src/MODULE.bazel.lock || -f MODULE.bazel.lock ]] || runuser -u podman -- cp /src/MODULE.bazel.lock .
    $unprivileged env $bazel_run --execution_log_json_file=$e/logs/fresh-$n.json $TARGETS" > "$e/logs/fresh-$n.log" 2>&1 || true
  for which in warm fresh; do
    [[ -s $e/logs/$which-$n.json ]] || { echo "$which build of $commit wrote no execution log:"; tail -8 "$e/logs/$which-$n.log"; exit 1; }
  done
  a=$(summary "$e/logs/warm-$n.json") b=$(summary "$e/logs/fresh-$n.json") c=$(outputs "$e/logs/warm-$n.json") d=$(outputs "$e/logs/fresh-$n.json")
  spawns=$(jq -c . "$e/logs/fresh-$n.json" | wc -l)
  loaded=$(sed -nE 's/.*\(([0-9]+) packages loaded.*/\1/p' "$e/logs/warm-$n.log" | tail -1)
  restarted=$(grep -c 'Starting local Bazel server' "$e/logs/warm-$n.log" || true)
  echo "commit $n ${commit:0:9}: $spawns spawns, packages loaded by the resumed server ${loaded:-?}, restarted $restarted, actions $([[ $a == "$b" ]] && echo same || echo DIFFERENT), outputs $([[ $c == "$d" ]] && echo same || echo different)"
  [[ $a == "$b" && $restarted == 0 ]] || failed=1
  rm -rf "$e/fresh-$n"
  # A server of an iteration that outlived it would keep its heap to the next ones.
  alive=$(pgrep -fc "output_base=$root/build" || true)
  [[ ${alive:-0} == 0 ]] || { echo "$alive Bazel servers left after commit $n"; failed=1; }
done
exit $failed
