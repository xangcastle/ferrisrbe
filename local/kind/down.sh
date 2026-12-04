#!/usr/bin/env bash
# Deletes the cluster and the scenarios' output bases and workspaces.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

kind delete cluster --name "$cluster" --kubeconfig "$KUBECONFIG"
chmod -R u+w "$state" 2>/dev/null || true
rm -rf "$state"
