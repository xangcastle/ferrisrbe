#!/usr/bin/env bash
# Sandbox runs (POST /api/sandboxes with a command) against the kind cluster of up.sh (rebuild with reload.sh first).
# Enables sandboxes on the replicas with a busybox template whose entrypoint execs its args, as sandbox.sh does, and
# checks that a run is ready without the agent's readiness probe, ends succeeded or failed with its exit code and log,
# stays RBE_SANDBOX_RUN_RETENTION_SECS before the leader reaps it, says why it ended (its command, an eviction, a DELETE),
# and that an agent sandbox is still ready only once its probe passes. Exits 1 on any mismatch.
set -uo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

busybox=docker.io/library/busybox:1.36.1
retention=90
api="http://127.0.0.1:30080/api/sandboxes"

podman image exists "$busybox" || podman pull "$busybox" >/dev/null
podman save -o "$state/busybox.tar" "$busybox" >/dev/null
kind load image-archive "$state/busybox.tar" --name "$cluster" >/dev/null

k apply -f - >/dev/null <<EOF
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata: {name: rbe-cache-leader, namespace: ferris}
rules:
- {apiGroups: [coordination.k8s.io], resources: [leases], verbs: [create]}
- {apiGroups: [coordination.k8s.io], resources: [leases], resourceNames: [rbe-cache], verbs: [get, update]}
- {apiGroups: [""], resources: [pods], verbs: [get, list, patch, create, delete]}
- {apiGroups: [""], resources: [pods/log], verbs: [get]}
---
apiVersion: v1
kind: ConfigMap
metadata: {name: ferris-sandbox-template, namespace: ferris}
data:
  pod.json: |
    {
      "apiVersion": "v1",
      "kind": "Pod",
      "metadata": {"labels": {"app": "ferris-sandbox"}},
      "spec": {
        "terminationGracePeriodSeconds": 6,
        "containers": [{
          "name": "sandbox",
          "image": "$busybox",
          "imagePullPolicy": "IfNotPresent",
          "command": ["/bin/sh", "-c", "echo warmed; exec \"\$@\"", "sandbox"],
          "args": ["/bin/sh", "-c", "touch /tmp/agent-ready; exec sleep 3600"],
          "readinessProbe": {"exec": {"command": ["test", "-f", "/tmp/agent-ready"]}, "periodSeconds": 1}
        }]
      }
    }
EOF
k patch sts rbe-cache --type strategic -p "$(
  cat <<EOF
{"spec": {"template": {"spec": {
  "volumes": [{"name": "sandbox-template", "configMap": {"name": "ferris-sandbox-template"}}],
  "containers": [{"name": "rbe-cache",
    "env": [{"name": "FERRIS_SANDBOX_POD_TEMPLATE", "value": "/etc/ferris-sandbox/pod.json"},
            {"name": "FERRIS_SANDBOX_RUN_RETENTION_SECS", "value": "$retention"}],
    "volumeMounts": [{"name": "sandbox-template", "mountPath": "/etc/ferris-sandbox"}]}]
}}}}
EOF
)" >/dev/null
k rollout status sts/rbe-cache --timeout=300s >/dev/null || exit 1
for _ in $(seq 1 60); do
  [[ $(curl -s -o /dev/null -w '%{http_code}' "$api") == 200 ]] && break
  sleep 2
done

failed=0
check() {
  if [[ $2 == "$3" ]]; then
    log "$1: $2"
  else
    log "$1: $2, expected $3"
    failed=1
  fi
}
field() { python3 -c 'import json, sys; v = json.load(sys.stdin).get(sys.argv[1]); print("" if v is None else str(v).lower())' "$1"; }
post() {
  curl -s -X POST -H 'content-type: application/json' "$api" -d "{\"job\": \"quality:build\", \"repo\": \"https://code.example.test/cosmos\", \"ref\": \"main\", \"run_id\": \"$1\"${2:+, \"command\": $2}}" | field id
}
state_of() { curl -s "$api/$1" | field state; }
until_state() {
  local id=$1 want=$2 have=
  for _ in $(seq 1 90); do
    have=$(state_of "$id")
    [[ $have == "$want" ]] && break
    sleep 1
  done
  echo "$have"
}

pass=$(post e2e-pass '["/bin/sh", "-c", "sleep 6; echo hello-run"]')
check "run while its command runs" "$(until_state "$pass" ready)" ready
check "run that exits 0" "$(until_state "$pass" succeeded)" succeeded
check "its exit code" "$(curl -s "$api/$pass" | field exit_code)" 0
check "its cause" "$(curl -s "$api/$pass" | field cause)" command
check "its log" "$(curl -s "$api/$pass/log" | tr '\n' ' ')" "warmed hello-run "

fail=$(post e2e-fail '["/bin/sh", "-c", "echo broken >&2; exit 3"]')
check "run that exits 3" "$(until_state "$fail" failed)" failed
check "its exit code" "$(curl -s "$api/$fail" | field exit_code)" 3
check "its reason" "$(curl -s "$api/$fail" | field reason)" error
check "its cause" "$(curl -s "$api/$fail" | field cause)" command

evict() {
  echo "{\"apiVersion\": \"policy/v1\", \"kind\": \"Eviction\", \"metadata\": {\"name\": \"$1\", \"namespace\": \"ferris\"}}" |
    k create --raw "/api/v1/namespaces/ferris/pods/$1/eviction" -f - >/dev/null
}
ignores_term='["/bin/sh", "-c", "trap : TERM; while :; do sleep 1; done"]'

evicted=$(post e2e-evicted "$ignores_term")
check "run to evict" "$(until_state "$evicted" ready)" ready
evict "$evicted"
check "evicted run" "$(until_state "$evicted" stopping)" stopping
check "its cause" "$(curl -s "$api/$evicted" | field cause)" evicted

deleted=$(post e2e-deleted "$ignores_term")
check "run to delete" "$(until_state "$deleted" ready)" ready
curl -s -o /dev/null -X DELETE "$api/$deleted"
check "deleted run" "$(until_state "$deleted" stopping)" stopping
check "its cause" "$(curl -s "$api/$deleted" | field cause)" cancelled

agent=$(post e2e-agent)
check "agent once its probe passes" "$(until_state "$agent" ready)" ready
check "agent is not a run" "$(curl -s "$api/$agent" | field run)" false
curl -s -o /dev/null -X DELETE "$api/$agent"

log "waiting past a reaper tick, within the ${retention} s retention"
sleep 65
check "finished run after a reaper tick" "$(curl -s -o /dev/null -w '%{http_code}' "$api/$pass")" 200
log "waiting past the retention and the next tick"
sleep $((retention + 60))
check "finished run after its retention" "$(curl -s -o /dev/null -w '%{http_code}' "$api/$pass")" 404
check "failed run after its retention" "$(curl -s -o /dev/null -w '%{http_code}' "$api/$fail")" 404
exit $failed
