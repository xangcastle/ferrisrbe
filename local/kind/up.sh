#!/usr/bin/env bash
# Builds the server and worker images of this checkout and starts them in kind:
# two rbe-cache replicas with leader election, one worker and SeaweedFS as S3.
# FERRIS_KIND_TMPFS=1 gives each replica its own tmpfs volume, so their disk
# usage differs and the leader handover can be exercised.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

bzl build ${ferris}//oci:server.arm64.image.load ${ferris}//oci:worker.arm64.image.load --output_groups=+tarball
bin="$(bzl info bazel-bin)/$ferris_bin/oci"

kind get clusters 2>/dev/null | grep -qx "$cluster" ||
  kind create cluster --name "$cluster" --config "$here/cluster.yaml" --kubeconfig "$KUBECONFIG"

for image in server worker; do
  kind load image-archive "$bin/$image.arm64.image.load/tarball.tar" --name "$cluster"
done
seaweed=docker.io/chrislusf/seaweedfs:latest
podman image exists "$seaweed" || podman pull "$seaweed"
podman save "$seaweed" -o "$state/seaweedfs.tar"
kind load image-archive "$state/seaweedfs.tar" --name "$cluster"
rm -f "$state/seaweedfs.tar"

if [[ "${FERRIS_KIND_TMPFS:-0}" == 1 ]]; then
  python3 - "$here/ferris.yaml" >"$state/ferris.yaml" <<'EOF'
import sys
s = open(sys.argv[1]).read()
claims = """  volumeClaimTemplates:
  - metadata: {name: data}
    spec:
      accessModes: [ReadWriteOnce]
      resources: {requests: {storage: 5Gi}}
"""
assert s.count(claims) == 1
s = s.replace(claims, "      volumes: [{name: data, emptyDir: {medium: Memory, sizeLimit: 3Gi}}]\n")
lease = "        - {name: FERRIS_LEADER_LEASE, value: rbe-cache}\n"
s = s.replace(lease, lease + '        - {name: FERRIS_LEADER_HANDOVER_MIN_GB, value: "1"}\n')
sys.stdout.write(s)
EOF
else
  cp "$here/ferris.yaml" "$state/ferris.yaml"
fi
kubectl apply -f "$state/ferris.yaml"

k rollout status deploy/seaweedfs --timeout=300s
for _ in $(seq 1 30); do
  k exec deploy/seaweedfs -- sh -c 'echo "s3.bucket.create -name ferris" | weed shell' 2>&1 |
    grep -qiE "created|exist" && break
  sleep 2
done
# The replicas started before the bucket existed; restart them against it.
k rollout restart sts/rbe-cache >/dev/null
k rollout status sts/rbe-cache --timeout=600s
k rollout status deploy/rbe-worker --timeout=300s
wait_replicas_ready
k get pods -L role -o wide
