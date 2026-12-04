#!/usr/bin/env bash
# Measures whether a foreign Bazel repository is worth warming: clones it at a commit, fetches what it needs on the `open` network, then
# times a cold `build --nobuild` of its targets with the network closed, in a new Bazel server each time, and says packages and targets.
# Usage: measure.sh <name> <git url> <ref> [targets]. Stops under 15 GiB free.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source "$here/net.sh"
name=$1 url=$2 ref=$3 targets=${4:-//...}
bazelisk_url=https://github.com/bazelbuild/bazelisk/releases/download/v1.30.0/bazelisk-linux-arm64
bazelisk_sha=b2bcc040c213b44586b121bda6d983c35df121b917c3a7a66fb16f2fa0df1a4f
image=localhost/ferris-foreign:latest
vm_dir=/var/ferris-foreign/$name

# The VM's disk grows on the Mac's while a repository is fetched, so space is watched during the fetch and its data removed if it runs out.
full=$(mktemp -u)
watch_disk() {
  while sleep 5; do
    (($(free_gib) >= MIN_FREE_GIB)) && continue
    echo "only $(free_gib) GiB free: stopping $name and removing its data"
    touch "$full"
    vm bash -c "podman ps -q --filter label=ferris-foreign=$name | xargs -r podman kill > /dev/null 2>&1; true"
    kill -TERM "$$"
    return
  done
}

room
vm mkdir -p /var/ferris-foreign/build
tar -C "$here" -cf - Containerfile | vm_untar /var/ferris-foreign/build
pod build -q -t "$image" --build-arg "BAZELISK_URL=$bazelisk_url" --build-arg "BAZELISK_SHA256=$bazelisk_sha" /var/ferris-foreign/build > /dev/null
networks_up
networks_check "$image"
echo "networks: ok"

vm mkdir -p "$vm_dir/home" "$vm_dir/src"
vm chown -R 1000:1000 "$vm_dir"
watch_disk &
watcher=$!
cleanup() {
  kill "$watcher" 2> /dev/null || true
  [[ -f $full ]] || return 0
  rm -f "$full"
  vm bash -c "podman ps -aq --filter label=ferris-foreign=$name | xargs -r podman rm -f > /dev/null 2>&1; rm -rf $vm_dir; fstrim /"
}
trap cleanup EXIT
trap 'exit 1' TERM
guest() { pod run --rm --init --label "ferris-foreign=$name" --network "$1" --user 1000:1000 --cap-drop all --security-opt no-new-privileges --security-opt label=disable \
  --memory "${FERRIS_FOREIGN_MEMORY:-6g}" -e HOME=/home/podman -v "$vm_dir/home:/home/podman" -v "$vm_dir/src:/src" -w /src "$image" bash -c "$2"; }
guest "$OPEN_NET" "[ -d /src/.git ] || (git init -q . && git remote add origin '$url'); git fetch -q --depth ${DEPTH:-1} origin '$ref' && git checkout -q -f FETCH_HEAD && git rev-parse HEAD"
startup="--output_user_root=/home/podman/bz --host_jvm_args=-XX:-UsePerfData --host_jvm_args=-Xmx$heap"
build="bazel $startup build --nobuild --repository_cache=/home/podman/rc --noremote_accept_cached --keep_going"
guest "$OPEN_NET" "$build $targets 2>&1 | tail -4; bazel $startup shutdown" || true
# What bazelisk resolved: a .bazelversion such as 8.x is looked up online each time.
version=$(guest "$OPEN_NET" "bazel --version" | sed 's/\x1b\[[0-9;]*m//g' | awk '/^bazel / {print $2}')
echo "bazel $version"
room

for pass in 1 2; do
  guest "$CLOSED_NET" "export USE_BAZEL_VERSION=$version; s=\$(date +%s.%N); timeout 1500 $build $targets > /home/podman/cold-$pass.log 2>&1; rc=\$?
    e=\$(date +%s.%N); echo rc=\$rc seconds=\$(echo \"\$e - \$s\" | bc 2>/dev/null || python3 -c \"print(\$e - \$s)\"); grep -hE 'Analyzed|ERROR' /home/podman/cold-$pass.log | tail -2; bazel $startup shutdown"
done
room
