#!/bin/bash
# As root, against a local FerrisRBE: CI builds make a warm profile, snapshot produce leases it, warms it on a thin volume and pushes
# a block image, and snapshot job-warm in a fresh namespace pulls that image and gets the server back with 0 packages loaded.
# Usage: produce_e2e.sh <snapshot> <server>
set -euo pipefail
source "$(dirname "$0")/../workspace.sh"
bazel_version=$({ grep -h "^USE_BAZEL_VERSION=" "$ferris_workspace/.bazeliskrc" 2>/dev/null || cat "$ferris_workspace/.bazelversion"; } | sed "s/^USE_BAZEL_VERSION=//" | head -1)
snapshot=$(realpath "$1")
server=$(realpath "$2")
e=/tmp/ferris-produce-e2e
cache=$e/cache
root=$cache/bazel/_bazel_podman
ws=$cache/builds/e2e
repo=$e/repo
grpc=19094
http=18088
# A random id, not the PID: concurrent jobs on one node share the kernel's device names, and each container's PIDs start alike.
id=$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')
pod=e2e-$id
F=$e/ferris/producer-$id
cleanup() {
  status=$?
  cd /
  [[ -n ${producer:-} ]] && kill -KILL -- "-$producer" 2> /dev/null || true
  [[ -n ${server_pid:-} ]] && kill "$server_pid" 2> /dev/null || true
  sleep 2
  "$snapshot" volume destroy --dir "$F" --pool "ferris-pool-$id" --device "ferris-snap-$id" --device "ferris-work-$id" 2> /dev/null || true
  if ((status != 0)); then
    tail -40 "$e/server.log" "$e/producer.log" 2> /dev/null || true
  fi
  umount -l "$e" 2> /dev/null || true
  rm -rf "$e"
}
rm -rf "$e"
trap cleanup EXIT
# On tmpfs: the job's overlay cannot take an upper layer on the container's own overlay root, as a pod's emptyDir is not.
mkdir -p "$e"
mount -t tmpfs -o size=10g tmpfs "$e"
mkdir -p "$e/server" "$e/central" "$e/node" "$e/metrics" "$root"
chown -R 1000:1000 "$cache"

env RUST_LOG=warn FERRIS_BIND_ADDRESS=127.0.0.1 FERRIS_PORT=$grpc FERRIS_HTTP_PORT=$http FERRIS_CACHE_DIR="$e/server" \
  FERRIS_BES_DATA_DIR="$e/server/bes" "$server" > "$e/server.log" 2>&1 &
server_pid=$!
for _ in $(seq 120); do curl -fs "http://127.0.0.1:$http/api/workers" > /dev/null && break || sleep 0.5; done

git init -q --bare "$repo.git"
src=$e/src
mkdir -p "$src/defs"
cd "$src"
echo "$bazel_version" > .bazelversion
echo 'module(name = "e2e")' > MODULE.bazel
# rc files as the jobs have them: a replay that read them on top of the profile's options would start a server the job's client kills.
printf 'startup --host_jvm_args=-Xmx2g\nbuild --nobuild_runfile_links --incompatible_strict_action_env\n' > .bazelrc
touch defs/BUILD.bazel
mkdir -p tools
printf '#!/bin/bash\nexec "$BAZEL_REAL" "$@"\n' > tools/bazel
chmod +x tools/bazel
printf 'def pkg(n):\n    for i in range(10):\n        native.genrule(name = "g%%d" %% i, outs = ["o%%d" %% i], cmd = "echo %%d > $@" %% (n * i))\n' > defs/defs.bzl
for n in $(seq 1 200); do
  mkdir -p "p/$n"
  printf 'load("//defs:defs.bzl", "pkg")\npkg(%d)\n' "$n" > "p/$n/BUILD.bazel"
done
git init -q -b main . && git add -A && git -c user.name=e2e -c user.email=e2e@local commit -qm e2e && git push -q "$repo.git" main
git --git-dir="$repo.git" symbolic-ref HEAD refs/heads/main
chown -R 1000:1000 "$e/repo.git"

as_job() { runuser -u podman -- env HOME=/home/podman "$@"; }
startup=(--output_user_root="$root" --output_base="$root/build" --host_jvm_args=-XX:-UsePerfData)
as_job git clone -q "$repo.git" "$ws"
for _ in $(seq 5); do
  (cd "$ws" && as_job bazel "${startup[@]}" build --bes_backend=grpc://127.0.0.1:$grpc \
    --build_metadata=JOB_NAME=e2e --build_metadata=REPO_URL="$repo" //... > /dev/null 2>&1)
done
(cd "$ws" && as_job bazel "${startup[@]}" shutdown)
rm -rf "${cache:?}"/*

set -m
env POD_NAME="$pod" FERRIS_GIT_USER=e2e FERRIS_GIT_TOKEN="ferris-leak-git-$id" FERRIS_CI_TOKEN="ferris-leak-ci-$id" \
  RBE_CI_TOKEN="ferris-leak-ci-$id" E2E_SECRET="ferris-leak-other-$id" FERRIS_DIR="$e/ferris" FERRIS_CACHE="$cache" FERRIS_SCRATCH="$F/scratch" FERRIS_METRICS_DIR="$e/metrics" \
  FERRIS_API_URL="http://127.0.0.1:$http" FERRIS_ORIGINS="$repo" FERRIS_BES_BACKEND="grpc://127.0.0.1:$grpc" \
  FERRIS_INTERVAL=5 FERRIS_IDLE_GC_SECONDS=2 FERRIS_POOL_SIZE=4G FERRIS_ENDPOINT="http://127.0.0.1:$grpc" \
  unshare --pid --fork --mount --mount-proc "$snapshot" produce > "$e/producer.log" 2>&1 &
producer=$!
set +m
for _ in $(seq 600); do
  grep -q '"published": {' "$F/state.json" 2> /dev/null && break
  kill -0 "$producer" 2> /dev/null || { echo "the producer stopped:"; tail -60 "$e/producer.log"; exit 1; }
  sleep 1
done
if ! grep -q '"published": {' "$F/state.json" 2> /dev/null; then
  echo "the producer published nothing in 10 minutes; its state, log, last replay and the server's profiles:"
  cat "$F/state.json" 2> /dev/null || true
  tail -60 "$e/producer.log" || true
  tail -30 "$F/warm.log" 2> /dev/null || true
  curl -fsS "http://127.0.0.1:$http/api/warm-profiles" | head -c 3000 || true
  exit 1
fi
grep -q "ferris_producer_published_timestamp_seconds{ordinal=\"$id\"" "$e/metrics/ferris_producer_$id.prom"
replays=$(curl -fsS "http://127.0.0.1:$http/api/warm-profiles" | jq -r '.profiles[0].warmed.replays')
[[ $replays == true ]] || { echo "the server says the producer's replay does not fall in the profile it warms"; exit 1; }
profile=$(jq -r '.profile' "$F/state.json")
generation=$(jq -r '.published.generation' "$F/state.json")
latest=$(FERRIS_ENDPOINT="http://127.0.0.1:$grpc" "$snapshot" image pull --name "warm/$profile/latest" "$e/latest.img" | jq -r '.generation')
[[ $latest == "$generation" ]] || { echo "warm/$profile/latest names generation $latest, not the published $generation"; exit 1; }
rm -f "$e/latest.img"
# The producer's server keeps running and listening; a job pod has a network of its own, this job shares the producer's, so the
# producer and its server stop first.
# SIGKILL: the producer is its namespace's PID 1, which ignores SIGTERM, and unshare waits for it.
kill -KILL -- "-$producer"
wait "$producer" 2> /dev/null || true
producer=

unshare --pid --fork --mount --mount-proc bash -euo pipefail -c "
  export FERRIS_DIR=$e/node FERRIS_CACHE=$cache FERRIS_SCRATCH=$e/job FERRIS_METRICS_DIR=$e/metrics FERRIS_CENTRAL_DIR=$e/central
  export FERRIS_API_URL=http://127.0.0.1:$http FERRIS_ENDPOINT=http://127.0.0.1:$grpc CI_JOB_NAME=e2e CI_PROJECT_URL=$repo
  '$snapshot' job-warm build
  cd \$(cat $e/job/workspace)
  runuser -u podman -- env HOME=/home/podman bazel ${startup[*]} build //... 2>&1 | tee $e/job.log
  if tr '\\0' '\\n' < /proc/\$(cat $root/build/server/server.pid.txt)/environ | grep ferris-leak- > $e/leaked.env; then
    echo \"the resumed server carries the producer's environment: \$(cut -d= -f1 $e/leaked.env | tr '\\n' ' ')\"
    exit 1
  fi"
leaked=$(grep -rlaE "ferris-leak-(git|other)-$id" "$e/central" "$e/job" 2> /dev/null | head -3 || true)
[[ -z $leaked ]] || { echo "the producer's secrets are in the dump: $leaked"; exit 1; }
if grep -rqaF "ferris-leak-ci-$id" "$e/central" 2> /dev/null; then
  echo "the producer's FerrisRBE token is in the dump, as Bazel's credential cache keeps it"
fi
if grep -q "discarding analysis cache" "$e/job.log"; then
  echo "the job's options differ from the replay's: $(grep "discarding analysis cache" "$e/job.log")"
  exit 1
fi
if grep -q "Starting local Bazel server" "$e/job.log" || ! grep -q "(0 packages loaded" "$e/job.log"; then
  echo "the job did not get the producer's server back"
  exit 1
fi
# A job no profile serves gets the repository's newest image for its files, without a server.
unshare --pid --fork --mount --mount-proc bash -euo pipefail -c "
  export FERRIS_DIR=$e/node FERRIS_CACHE=$cache FERRIS_SCRATCH=$e/other FERRIS_METRICS_DIR=$e/metrics FERRIS_CENTRAL_DIR=$e/central
  export FERRIS_API_URL=http://127.0.0.1:$http FERRIS_ENDPOINT=http://127.0.0.1:$grpc CI_JOB_NAME=unprofiled CI_PROJECT_URL=$repo
  '$snapshot' job-warm build 2>&1 | tee $e/other.log
  test -d $ws/.git"
grep -q "no profile serves unprofiled" "$e/other.log" || { echo "the unprofiled job did not fall back to the repository's image"; exit 1; }
if grep -q "resumed the Bazel server" "$e/other.log"; then
  echo "the unprofiled job resumed a server from an image no profile of it made"
  exit 1
fi
echo "produce e2e: leased, warmed, pushed; the job pulled the image and resumed with 0 packages loaded; an unprofiled job got its files"
