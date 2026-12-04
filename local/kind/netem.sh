#!/usr/bin/env bash
# Adds latency to SeaweedFS's responses, to approach S3: netem.sh <ms> | off
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

pod=$(k get pods -l app=seaweedfs -o jsonpath='{.items[0].metadata.name}')
pid=$(podman exec "$node" sh -c "crictl inspect -o go-template --template '{{.info.pid}}' \$(crictl ps -q --label io.kubernetes.pod.name=$pod | head -1)")
if [[ "${1:-}" == off ]]; then
  podman exec "$node" nsenter -t "$pid" -n tc qdisc del dev eth0 root 2>/dev/null || true
else
  podman exec "$node" nsenter -t "$pid" -n tc qdisc replace dev eth0 root netem delay "${1:?ms or off}ms"
fi
podman exec "$node" nsenter -t "$pid" -n tc qdisc show dev eth0
