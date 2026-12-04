#!/bin/bash
# The central producer end to end against a local server with its CAS on S3 (SeaweedFS): CI builds of a synthetic repository feed the BES, a
# producer in the runner image leases their profile, warms it and pushes a block image, and job pods on a node without a generation pull it
# through signed S3 URLs into the node's cache and resume the server; after a second commit two pods at once share one pull of the new
# generation and the old one is collected. Needs podman machine (root, dm-thin).
# Usage: run.sh [runner image]; it runs this branch's server, snapshot and bazel/gitlab scripts, and exits 1 unless every job's server
# reloads no package.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source "$here/../../workspace.sh"
# Built on this machine; build:macos's Apple cc toolchain leaves ring's C objects out of the link.
bzl() { (cd "$ferris_workspace" && COSMOS_REMOTE=off bazel "$1" --noenable_platform_specific_config --ui_event_filters=-info,-stdout --noshow_progress "${@:2}"); }
image=${1:?usage: run.sh <runner image>}
dir=${FERRIS_LOCAL_DIR:-$HOME/.cache/ferris-producer-local}
vm_dir=/var/ferris-producer-local
grpc_port=${FERRIS_LOCAL_GRPC_PORT:-19094}
http_port=${FERRIS_LOCAL_HTTP_PORT:-18088}
s3=http://127.0.0.1:8333
host=host.containers.internal
repo=/srv/repo
cache=/home/podman/.cache
workspace=$cache/builds/repo
startup="--output_user_root=$cache/bazel/_bazel_podman --output_base=$cache/bazel/_bazel_podman/build --host_jvm_args=-XX:-UsePerfData"
unset CONTAINERS_CONF

vm() { printf '%q ' "$@" | podman machine ssh -- sudo bash -s; }
pod() { vm podman "$@"; }
api() { curl -fsS "http://127.0.0.1:$http_port$1"; }
log() { echo "$(date -u +%T) $*"; }

producer_logs() { pod logs ferris-producer-0 2>&1 || true; }

wait_published() {
  local logs=""
  for _ in $(seq 120); do
    logs=$(producer_logs)
    [[ $(grep -c "published" <<< "$logs" || true) -ge $1 ]] && return 0
    grep -q "could not" <<< "$logs" && break
    sleep 5
  done
  grep -E "could not|error|ERROR" <<< "$logs" | tail -20
  return 1
}

reset_vm() {
  pod rm -f -v ferris-producer-0 ferris-s3 > /dev/null 2>&1 || true
  vm bash -c 'umount -l /var/ferris-producer-local/* 2> /dev/null; for d in ferris-snap-0 ferris-work-0 ferris-pool-0; do
    dmsetup remove -f "$d" 2> /dev/null || true; done; losetup -D; fstrim / > /dev/null' || true
}
trap 'reset_vm; kill ${watchdog:-} ${server:-} 2> /dev/null' EXIT
# A hung podman machine ssh would otherwise block the run forever.
(sleep "${FERRIS_LOCAL_TIMEOUT:-900}" && echo "timed out" && kill -TERM 0) &
watchdog=$!

mkdir -p "$dir/bin"
bzl build --platforms=//platforms:linux_arm64 ${ferris}//:ferris-runner && cp -f "$(bzl info --platforms=//platforms:linux_arm64 bazel-bin)/$ferris_bin/ferris-runner" "$dir/bin/snapshot"
bzl build ${ferris}//:ferris-server && cp -f "$(bzl info bazel-bin)/$ferris_bin/ferris-server" "$dir/bin/server"
chmod +x "$dir/bin/snapshot" "$dir/bin/server"

reset_vm
# SeaweedFS checks SigV4 for this identity, so a URL the server signs wrongly fails the pull instead of passing unnoticed.
printf '{"identities": [{"name": "ferris", "credentials": [{"accessKey": "ferris", "secretKey": "ferris-secret"}],
  "actions": ["Admin", "Read", "Write", "List"]}]}' > "$dir/s3.json"
pod run -d --name ferris-s3 -p 8333:8333 -v "$dir/s3.json:/etc/s3.json:ro" docker.io/chrislusf/seaweedfs:3.97 \
  server -s3 -s3.port=8333 -s3.config=/etc/s3.json -dir=/data -master.volumeSizeLimitMB=256 > /dev/null
until pod exec ferris-s3 sh -c 'echo "s3.bucket.create -name cas; s3.bucket.list" | weed shell' 2> /dev/null | grep -qw cas; do
  sleep 2
done
log "S3 at $s3"

rm -rf "$dir/server"
mkdir -p "$dir/server"
FERRIS_BIND_ADDRESS=0.0.0.0 FERRIS_PORT=$grpc_port FERRIS_HTTP_PORT=$http_port FERRIS_CACHE_DIR="$dir/server/cache" \
  FERRIS_BES_DATA_DIR="$dir/server/bes" FERRIS_CAS_S3_BUCKET=cas FERRIS_CAS_S3_PREFIX=local/ AWS_ENDPOINT=$s3 AWS_ALLOW_HTTP=true \
  AWS_ACCESS_KEY_ID=ferris AWS_SECRET_ACCESS_KEY=ferris-secret AWS_REGION=us-east-1 RUST_LOG=warn \
  "$dir/bin/server" > "$dir/server/log" 2>&1 &
server=$!
until api /readyz > /dev/null 2>&1; do
  kill -0 "$server" 2> /dev/null || {
    tail -3 "$dir/server/log"
    exit 1
  }
  sleep 0.5
done
log "server on :$grpc_port and :$http_port"

vm bash -c "rm -rf $vm_dir && mkdir -p $vm_dir/src $vm_dir/ferris && cd $vm_dir/src &&
  echo 'module(name = \"repo\")' > MODULE.bazel && echo 8.8.2 > .bazelversion && mkdir -p defs && touch defs/BUILD.bazel &&
  printf 'def pkg(n):\n    for i in range(20):\n        native.genrule(name = \"g%%d\" %% i, outs = [\"o%%d.txt\" %% i], cmd = \"echo %%d > \$@\" %% (n * i))\n' > defs/defs.bzl &&
  for n in \$(seq 1 300); do mkdir -p p/\$n && printf 'load(\"//defs:defs.bzl\", \"pkg\")\npkg(%d)\n' \$n > p/\$n/BUILD.bazel; done &&
  git init -q -b main && git -c user.email=l@l -c user.name=l add -A && git -c user.email=l@l -c user.name=l commit -qm init &&
  git clone -q --bare . $vm_dir/repo.git && git remote add origin $vm_dir/repo.git && chown -R 1000:1000 $vm_dir/repo.git"
log "repository with 300 packages at $repo"

jobs_script="git clone -q $repo.git $workspace && cd $workspace && for i in 1 2 3 4 5; do
  bazel $startup build --bes_backend=grpc://$host:$grpc_port --build_metadata=JOB_NAME=quality:build --build_metadata=REPO_URL=$repo //... 2>&1 |
  grep -E 'Analyzed|ERROR' | tail -1; done"
pod run --rm -v "$vm_dir/repo.git:$repo.git:ro,z" --user podman -e HOME=/home/podman "$image" bash -c "$jobs_script"
log "profiles: $(api /api/warm-profiles | jq -c '[.profiles[] | {id, command, workspace, jobs}]')"

pod run -d --name ferris-producer-0 --privileged --user root -v /dev:/dev -v "$vm_dir/ferris:/var/lib/ferris:z" -v "$vm_dir/repo.git:$repo.git:ro,z" \
  -v "$dir/bin/snapshot:/usr/local/bin/ferris-runner:ro" \
  -e POD_NAME=ferris-producer-0 -e FERRIS_API_URL="http://$host:$http_port" -e FERRIS_ENDPOINT="http://$host:$grpc_port" \
  -e FERRIS_TOKEN_ENV=FERRIS_CI_TOKEN -e FERRIS_CI_TOKEN=local -e FERRIS_ORIGINS=$repo -e FERRIS_BES_BACKEND="grpc://$host:$grpc_port" \
  -e FERRIS_INTERVAL=20 -e FERRIS_IDLE_GC_SECONDS=5 -e FERRIS_POOL_SIZE=20G -e FERRIS_SCRATCH=/var/lib/ferris/scratch \
  "$image" /usr/local/bin/ferris-runner produce > /dev/null
job_script="ferris-runner job-warm build && cd \$(cat /scratch/workspace) &&
  runuser -u podman -- env HOME=/home/podman bazel $startup build //... 2>&1 | grep -E 'Analyzed|ERROR' | tail -1"

# A job pod on a node without a generation of its own: /var/lib/ferris empty and read-only, the node's central image cache shared.
# Host network because signed URLs name S3 at 127.0.0.1; a concurrent job gets its own, since resumed servers keep the dumped port.
job() {
  pod run --rm --privileged --user root --network "${2:-host}" -v /dev:/dev -v "$vm_dir/node:/var/lib/ferris:ro,z" \
    -v "$vm_dir/central:/var/lib/ferris-central:z" -v "$dir/bin/snapshot:/usr/local/bin/ferris-runner:ro" \
    --mount type=tmpfs,destination=/scratch,tmpfs-size=4g \
    -e FERRIS_API_URL="http://$host:$http_port" -e FERRIS_ENDPOINT="http://$host:$grpc_port" -e FERRIS_TOKEN_ENV=FERRIS_CI_TOKEN \
    -e FERRIS_CI_TOKEN=local -e CI_JOB_NAME=quality:build -e CI_PROJECT_URL=$repo "$image" bash -c "$job_script" 2>&1 | sed "s/^/$1: /"
}

check_job() {
  grep -q "^$1: .*(0 packages loaded" <<< "$2" || {
    log "job $1 reloaded packages or failed"
    exit 1
  }
}

wait_published 1
vm bash -c "mkdir -p $vm_dir/node $vm_dir/central"
t=$(date +%s)
a=$(job a)
echo "$a"
check_job a "$a"
read -r from_s3 chunks < <(grep -oE '[0-9]+ of [0-9]+ chunks from S3' <<< "$a" | awk '{print $1, $3}')
[[ -n ${chunks:-} && $from_s3 == "$chunks" ]] || {
  log "only ${from_s3:-0} of ${chunks:-?} chunks came from S3"
  exit 1
}
log "job a pulled generation 1 into the node's cache and resumed in $(($(date +%s) - t)) s"

vm bash -c "sed -i 's/pkg(1)/pkg(1001)/' $vm_dir/src/p/1/BUILD.bazel && cd $vm_dir/src && git -c user.email=l@l -c user.name=l commit -qam change &&
  chown -R 0:0 $vm_dir/repo.git && git push -q origin main && chown -R 1000:1000 $vm_dir/repo.git"
log "a second commit changes one package"
wait_published 2
grep -E "warmed|pushed|published" <<< "$(producer_logs)" || true
log "image for quality:build: $(api "/api/warm-images?job=quality:build&repo=$repo" | jq -c '{image, generation}')"
log "replay: $(api /api/warm-profiles | jq -c '[.profiles[] | .warmed.replays]')"

t=$(date +%s)
job b > "$dir/job-b.log" &
b=$!
job c bridge > "$dir/job-c.log" &
wait "$b" $!
cat "$dir/job-b.log" "$dir/job-c.log"
check_job b "$(cat "$dir/job-b.log")"
check_job c "$(cat "$dir/job-c.log")"
pulls=$(cat "$dir/job-b.log" "$dir/job-c.log" | grep -c "pulled image" || true)
[[ $pulls == 1 ]] || {
  log "jobs b and c pulled $pulls times, not once"
  exit 1
}
cached=$(vm bash -c "ls $vm_dir/central/*.img | wc -l")
[[ $cached == 1 ]] || {
  log "$cached images left in the node's cache, not 1"
  exit 1
}
log "jobs b and c shared one pull of generation 2 and resumed in $(($(date +%s) - t)) s; generation 1 was collected"
