#!/bin/bash
# A server dumped with and without --watchfs, restored in fresh containers that change files after the restore (and, over a fresh dump, before it), with the page cache dropped first; IOPS=<n> throttles the disk like a gp3 volume. Needs root podman.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source "$here/criu.sh"
if command -v podman >/dev/null && podman machine inspect >/dev/null 2>&1; then
  node() { podman machine ssh -- "sudo bash -c $(printf %q "$*")"; }
  pod() { podman -c podman-machine-default-root "$@"; }
else
  node() { sudo bash -c "$*"; }
  pod() { sudo podman "$@"; }
fi
vol=/var/ferris-watchfs
throttle=(); [[ -n ${IOPS:-} ]] && throttle=(--device-read-iops "/dev/vda:$IOPS" --device-write-iops "/dev/vda:$IOPS")
run() { pod run --rm --privileged "${throttle[@]}" -e MODE="$1" -e PKGS="${PKGS:-2000}" -e CHANGE_BEFORE_RESTORE="${3:-0}" -e DROP_CACHES="${DROP_CACHES:-1}" -v "$vol:/vol" -v "$here:/x:ro" ferris-ephemeral bash "/x/$2"; }
pod build -q -t ferris-ephemeral -f "$here/Containerfile" "$(criu_context)" >/dev/null
node "rm -rf $vol && mkdir -p $vol"
for mode in nowatchfs watchfs; do
  run $mode watchfs_e2e.sh
  run $mode watchfs_pod.sh
  if [[ ${BEFORE:-1} == 1 ]]; then
    run $mode watchfs_e2e.sh
    run $mode watchfs_pod.sh 1
  fi
done
node "rm -rf $vol"
