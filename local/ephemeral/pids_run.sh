#!/bin/bash
# Runs pids_e2e.sh in a privileged container of the harness image with a Linux arm64 snapshot binary. Needs root podman. Usage: pids_run.sh <snapshot>
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source "$here/criu.sh"
source "$here/../workspace.sh"
snapshot=$(realpath "$1")
if command -v podman >/dev/null && podman machine inspect >/dev/null 2>&1; then
  pod() { podman -c podman-machine-default-root "$@"; }
else
  pod() { sudo podman "$@"; }
fi
pod build -q -t ferris-ephemeral -f "$here/Containerfile" "$(criu_context)" >/dev/null
pod run --rm --privileged -v "$ferris_workspace:/workspace:ro" -v "$snapshot:/usr/local/bin/ferris-runner:ro" ferris-ephemeral \
  bash "/workspace/${here#"$ferris_workspace"/}/pids_e2e.sh" /usr/local/bin/ferris-runner
