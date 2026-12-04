#!/bin/bash
# As root, against a local FerrisRBE: snapshot produce --once, a producer that keeps nothing between rounds, warms a profile cold and
# publishes it; a round at the same commit only announces it; a round after a new commit starts from the generation the leader serves (the first one), gets the
# server back, publishes uploading only the chunks it changed; snapshot prefetch takes each image onto the node, the second one from the
# chunks of the first; and snapshot job-warm resumes the prefetched image, pulling nothing, with 0 packages loaded for a
# client dropped as a sandbox drops it (rbe-sandbox.yaml: podman, no capabilities, no_new_privs).
# Usage: once_e2e.sh <snapshot> <server>
set -euo pipefail
source "$(dirname "$0")/../workspace.sh"
bazel_version=$({ grep -h "^USE_BAZEL_VERSION=" "$ferris_workspace/.bazeliskrc" 2>/dev/null || cat "$ferris_workspace/.bazelversion"; } | sed "s/^USE_BAZEL_VERSION=//" | head -1)
snapshot=$(realpath "$1")
server=$(realpath "$2")
e=/tmp/ferris-once-e2e
cache=$e/cache
root=$cache/bazel/_bazel_podman
ws=$cache/builds/e2e
repo=$e/repo
grpc=19194
http=18188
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

once() {
  env POD_NAME="$pod" FERRIS_DIR="$e/ferris" FERRIS_CACHE="$cache" FERRIS_SCRATCH="$F/scratch" FERRIS_METRICS_DIR="$e/metrics" \
    FERRIS_API_URL="http://127.0.0.1:$http" FERRIS_ORIGINS="$repo" FERRIS_BES_BACKEND="grpc://127.0.0.1:$grpc" \
    FERRIS_IDLE_GC_SECONDS=2 FERRIS_POOL_SIZE=4G FERRIS_ENDPOINT="http://127.0.0.1:$grpc" \
    unshare --pid --fork --mount --mount-proc "$snapshot" produce --once > "$e/once-$1.log" 2>&1 || {
    echo "round $1 failed:"
    tail -60 "$e/once-$1.log"
    tail -30 "$F/warm.log" 2> /dev/null || true
    exit 1
  }
}
published() { jq -r '.published.generation' "$F/state.json"; }
prefetch() {
  env FERRIS_DIR="$e/node" FERRIS_CACHE="$cache" FERRIS_SCRATCH="$e/prefetch" FERRIS_CENTRAL_DIR="$e/central" \
    FERRIS_API_URL="http://127.0.0.1:$http" FERRIS_ENDPOINT="http://127.0.0.1:$grpc" CI_PROJECT_URL="$repo" \
    unshare --mount "$snapshot" prefetch e2e > "$e/prefetch-$1.log" 2>&1 || {
    echo "prefetch $1 failed:"
    tail -30 "$e/prefetch-$1.log"
    exit 1
  }
}
latest() { FERRIS_ENDPOINT="http://127.0.0.1:$grpc" "$snapshot" image pull --name "warm/$profile/latest" "$e/latest.img" | jq -r '.generation'; }

once cold
grep -q "warming .* cold" "$e/once-cold.log" || { echo "the first round did not start cold"; exit 1; }
profile=$(jq -r '.profile' "$F/state.json")
first=$(published)
[[ $(latest) == "$first" ]] || { echo "warm/$profile/latest does not name the first generation $first"; exit 1; }

once again
[[ $(published) == "$first" ]] || { echo "a round at the same commit published generation $(published) instead of announcing $first"; exit 1; }
if grep -q "pulled image\|pushed image" "$e/once-again.log"; then
  echo "a round at the same commit moved an image"
  exit 1
fi
prefetch first
grep -q "ferris: e2e has .* on the node" "$e/prefetch-first.log" || { echo "the first prefetch took no image"; cat "$e/prefetch-first.log"; exit 1; }

cd "$src"
mkdir -p p/201
printf 'load("//defs:defs.bzl", "pkg")\npkg(201)\n' > p/201/BUILD.bazel
git add -A && git -c user.name=e2e -c user.email=e2e@local commit -qm next && git push -q "$repo.git" main

once next
grep -q "pulled image warm/$profile/$first " "$e/once-next.log" || { echo "the round after a commit did not start from warm/$profile/$first, the generation the leader serves"; exit 1; }
grep -q "resumed the Bazel server" "$e/once-next.log" || { echo "the round after a commit did not get the server back"; exit 1; }
second=$(published)
[[ $second != "$first" && $(latest) == "$second" ]] || { echo "the round after a commit did not publish a new latest generation"; exit 1; }
read -r chunks uploaded < <(sed -nE 's/.*pushed image [^:]+: ([0-9]+) chunks.*uploaded ([0-9]+) new chunks.*/\1 \2/p' "$e/once-next.log")
((uploaded < chunks)) || { echo "the round after a commit uploaded $uploaded of $chunks chunks"; exit 1; }
rm -f "$e/latest.img"
prefetch second
reused=$(sed -nE 's/.*pulled image warm\/[^ ]+ .*, ([0-9]+) from the base,.*/\1/p' "$e/prefetch-second.log")
((${reused:-0} > 0)) || { echo "the second prefetch reused no chunk of the first image"; cat "$e/prefetch-second.log"; exit 1; }

unshare --pid --fork --mount --mount-proc bash -euo pipefail -c "
  export FERRIS_DIR=$e/node FERRIS_CACHE=$cache FERRIS_SCRATCH=$e/job FERRIS_METRICS_DIR=$e/metrics FERRIS_CENTRAL_DIR=$e/central
  export FERRIS_API_URL=http://127.0.0.1:$http FERRIS_ENDPOINT=http://127.0.0.1:$grpc CI_JOB_NAME=e2e CI_PROJECT_URL=$repo
  '$snapshot' job-warm build 2> $e/job-warm.log || { cat $e/job-warm.log; exit 1; }
  cd \$(cat $e/job/workspace)
  unprivileged='setpriv --reuid=1000 --regid=1000 --clear-groups --inh-caps=-all --bounding-set=-all --no-new-privs env HOME=/home/podman'
  \$unprivileged grep -E '^(CapEff|CapBnd|NoNewPrivs)' /proc/self/status | tee $e/job-privileges.log
  \$unprivileged bazel ${startup[*]} build //... 2>&1 | tee $e/job.log"
if grep -q "pulled image" "$e/job-warm.log"; then
  echo "the job pulled an image the prefetch had taken"
  cat "$e/job-warm.log"
  exit 1
fi
if ! grep -qE '^CapEff:\s+0+$' "$e/job-privileges.log" || ! grep -qE '^NoNewPrivs:\s+1$' "$e/job-privileges.log"; then
  echo "the job's client was not dropped as a sandbox drops it"
  cat "$e/job-privileges.log"
  exit 1
fi
if grep -q "Starting local Bazel server" "$e/job.log" || ! grep -q "(0 packages loaded" "$e/job.log"; then
  echo "the job did not get the server of the incremental round back"
  exit 1
fi
echo "once e2e: cold round published; same-commit round only announced; next round resumed from the generation the leader serves and uploaded $uploaded of $chunks chunks; the prefetch reused $reused chunks; the job resumed the prefetched image with 0 packages loaded"
