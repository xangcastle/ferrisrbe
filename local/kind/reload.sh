#!/usr/bin/env bash
# Rebuilds the images of this checkout, loads them into the running cluster
# and restarts the replicas and the worker on them.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

bzl build ${ferris}//oci:server.arm64.image.load ${ferris}//oci:worker.arm64.image.load --output_groups=+tarball
bin="$(bzl info bazel-bin)/$ferris_bin/oci"
for image in server worker; do
  kind load image-archive "$bin/$image.arm64.image.load/tarball.tar" --name "$cluster"
done
k rollout restart sts/rbe-cache deploy/rbe-worker >/dev/null
k rollout status sts/rbe-cache --timeout=600s
k rollout status deploy/rbe-worker --timeout=300s
wait_replicas_ready
k get pods -L role
