#!/usr/bin/env bash
# Warms a foreign Bazel repository end to end, with the network closed: FerrisRBE's server learns the profile of its CI builds, `snapshot
# produce --once` warms and dumps it, `snapshot prefetch` takes the image onto the node and `snapshot job-warm` resumes it for a client
# dropped as a sandbox drops it, RESUMES times. measure.sh must have cloned and fetched the repository first.
# SCRIPT=inside_commits.sh compares a resumed server's actions with a fresh one's over COMMITS commits instead.
# Usage: warm.sh <name> <targets> <bazel version>; needs ~/.cache/ferris-foreign/bin/{snapshot,server,criu} built for linux/arm64.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source "$here/net.sh"
name=$1 targets=$2 version=$3
bin=${FERRIS_FOREIGN_BIN:-$HOME/.cache/ferris-foreign/bin}
vm_dir=/var/ferris-foreign/$name
image=localhost/ferris-foreign:latest
resumes=${RESUMES:-20}

room
for tool in snapshot server criu; do [[ -x $bin/$tool ]] || { echo "no $bin/$tool"; exit 1; }; done
vm mkdir -p "$vm_dir/bin" "$vm_dir/e2e"
tar -C "$bin" -cf - snapshot server criu | vm_untar "$vm_dir/bin"
tar -C "$here" -cf - inside.sh inside_commits.sh | vm_untar "$vm_dir/bin"
vm rm -rf "$vm_dir/e2e"
vm mkdir -p "$vm_dir/e2e"
watch_disk() {
  while sleep 5; do
    (($(free_gib) >= MIN_FREE_GIB)) && continue
    echo "only $(free_gib) GiB free: stopping $name"
    vm bash -c "podman ps -q --filter label=ferris-foreign=$name | xargs -r podman kill > /dev/null 2>&1; true"
    return
  done
}
cleanup() {
  kill "${watcher:-}" 2> /dev/null || true
  vm bash -c "podman ps -aq --filter label=ferris-foreign=$name | xargs -r podman rm -f > /dev/null 2>&1; rm -rf $vm_dir/e2e; fstrim /" || true
}
trap cleanup EXIT
watch_disk &
watcher=$!
networks_up
networks_check "$image"
pod run --rm --init --label "ferris-foreign=$name" --network "$CLOSED_NET" --privileged --security-opt label=disable --memory "$memory" \
  --tmpfs /tmp:size=2g -v /dev:/dev -v "$vm_dir/bin:/opt/ferris:ro" -v "$vm_dir/home:/home/podman" -v "$vm_dir/src:/src:ro" \
  -v "$vm_dir/e2e:/e2e" -e "TARGETS=$targets" -e "USE_BAZEL_VERSION=$version" -e "RESUMES=$resumes" -e "COMMITS=${COMMITS:-3}" \
  -e "HEAP=$heap" -e "POOL=${FERRIS_FOREIGN_POOL:-12G}" "$image" bash "/opt/ferris/${SCRIPT:-inside.sh}"
