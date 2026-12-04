#!/bin/bash
# Golden volume, dm-thin clones, a copy and overlays, each restored in a fresh container. Needs root podman and a Linux kernel with dm-thin.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source "$here/criu.sh"
if command -v podman >/dev/null && podman machine inspect >/dev/null 2>&1; then
  node() { podman machine ssh -- sudo bash "$here/node.sh" "$@"; }
  pod() { podman -c podman-machine-default-root "$@"; }
else
  node() { sudo bash "$here/node.sh" "$@"; }
  pod() { sudo podman "$@"; }
fi
run() { pod run --rm --privileged -e LABEL="$1" -e PKGS="${PKGS:-2000}" -v "/var/ferris-ephemeral/$2:/vol" -v "$here:/x:ro" ferris-ephemeral bash "/x/$3"; }
trap 'node teardown' EXIT
pod build -q -t ferris-ephemeral -f "$here/Containerfile" "$(criu_context)" >/dev/null
node teardown
node setup
run golden golden golden.sh
node variants
run clone clone1 pod.sh
run copy copy pod.sh
run overlay-xino-on overlay-on pod.sh
run overlay-xino-off overlay-off pod.sh
for i in 2 3 4; do run "concurrent-clone$i" "clone$i" pod.sh & done
wait
