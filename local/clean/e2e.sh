#!/usr/bin/env bash
# Installs FerrisRBE in a kind cluster of its own from the chart (../../chart, values.yaml), with no Cosmos value, and checks what a first user would: how long
# from `apply` to a remote build, that the tokens are needed, that a build survives a leader change, that the workers scale with the queue,
# that results are cached, and that nothing asks for a Cosmos host. The cluster's DNS answers NXDOMAIN to those, and logs every question; a
# probe shows it does. Needs podman machine, kind and helm; `down` deletes the cluster.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source "$here/../workspace.sh"
repo=$ferris_workspace
bzl() { (cd "$repo" && COSMOS_REMOTE=${COSMOS_REMOTE:-off} bazel "$1" --noenable_platform_specific_config "${@:2}"); }
state=${FERRIS_CLEAN_DIR:-$HOME/.cache/ferrisrbe-clean}
cluster=ferris-clean
blocked=${FERRIS_BLOCKED_DOMAINS:-blocked.invalid}
mkdir -p "$state"
export KUBECONFIG=$state/kubeconfig KIND_EXPERIMENTAL_PROVIDER=podman
unset CONTAINERS_CONF
log() { echo "[$(date +%H:%M:%S)] $*"; }
k() { kubectl -n ferris "$@"; }
failed=0
check() { if [[ $2 == "$3" ]]; then log "$1: $2"; else log "$1: $2, expected $3"; failed=1; fi; }

[[ ${1:-} != down ]] || { kind delete cluster --name "$cluster"; exit; }

bzl build ${ferris}//oci:server.arm64.image.load ${ferris}//oci:worker.arm64.image.load --output_groups=+tarball --remote_download_regex='.*/tarball[.]tar' > /dev/null 2>&1
bin=$(bzl info bazel-bin 2> /dev/null)/$ferris_bin/oci
kind get clusters 2> /dev/null | grep -qx "$cluster" ||
  kind create cluster --name "$cluster" --config "$here/cluster.yaml" --kubeconfig "$KUBECONFIG" > /dev/null 2>&1
for image in server worker; do kind load image-archive "$bin/$image.arm64.image.load/tarball.tar" --name "$cluster" > /dev/null 2>&1; done
seaweed=docker.io/chrislusf/seaweedfs:latest
podman image exists "$seaweed" || podman pull "$seaweed" > /dev/null
podman save "$seaweed" -o "$state/seaweedfs.tar"
kind load image-archive "$state/seaweedfs.tar" --name "$cluster" > /dev/null 2>&1
rm -f "$state/seaweedfs.tar"

# The cluster's DNS refuses Cosmos's names and logs every query.
kubectl -n kube-system get cm coredns -o json | python3 -c '
import json, sys
cm = json.load(sys.stdin)
core = cm["data"]["Corefile"]
if "ferris-clean" not in core:
    zones = "".join("template ANY ANY %s {\n           rcode NXDOMAIN\n        }\n        " % z for z in sys.argv[1].split())
    core = core.replace("    errors\n", "    # ferris-clean\n    errors\n    log\n    " + zones, 1)
cm["data"]["Corefile"] = core
print(json.dumps({"data": cm["data"]}))' "$blocked" > "$state/coredns.json"
kubectl -n kube-system patch cm coredns --type merge --patch-file "$state/coredns.json" > /dev/null
kubectl -n kube-system rollout restart deploy/coredns > /dev/null
kubectl -n kube-system rollout status deploy/coredns --timeout=180s > /dev/null
dns_log() { kubectl -n kube-system logs -l k8s-app=kube-dns --tail=-1 2> /dev/null; }
asked() { dns_log | grep -cE "$(tr ' ' '|' <<< "$blocked")" || true; }


# The clock: from the manifests to a remote build, with the images, the DNS and a bucket already there.
kubectl apply -f <(printf 'apiVersion: v1\nkind: Namespace\nmetadata: {name: ferris}\n') > /dev/null
kubectl apply -n ferris -f "$here/seaweedfs.yaml" > /dev/null
k create secret generic ferris-s3 --from-literal=AWS_ACCESS_KEY_ID=local --from-literal=AWS_SECRET_ACCESS_KEY=local --dry-run=client -o yaml | k apply -f - > /dev/null
k rollout status deploy/seaweedfs --timeout=180s > /dev/null
for _ in $(seq 30); do k exec deploy/seaweedfs -- sh -c 'echo "s3.bucket.create -name ferris" | weed shell' 2>&1 | grep -qiE 'created|exist' && break || sleep 2; done
asked_before=$(asked)
started=$(date +%s)
helm upgrade --install ferrisrbe "$here/../../chart" -n ferris -f "$here/values.yaml" --wait --timeout=600s > /dev/null
for _ in $(seq 60); do curl -fs -o /dev/null "http://127.0.0.1:31080/readyz" && break || sleep 1; done

secret() { k get secret ferrisrbe-tokens -o "jsonpath={.data.$1}" | base64 -d; }
token=$(secret client)
ws=$state/ws ob=$state/ob run=$RANDOM$RANDOM
mkdir -p "$ws"
echo 'module(name = "clean")' > "$ws/MODULE.bazel"
echo '8.8.2' > "$ws/.bazelversion"
python3 - "$run" > "$ws/BUILD.bazel" <<'PY'
import sys
print('platform(name = "linux_rbe", exec_properties = {"OSFamily": "linux"})')
for i in range(48):
    print(f'genrule(name = "r{i}", outs = ["r{i}.txt"], cmd = "sleep 2; echo run{sys.argv[1]} {i} > $@")')
PY
build() {
  (cd "$ws" && bazel --nohome_rc --nosystem_rc --output_base="$ob" build --remote_executor=grpc://127.0.0.1:31094 --remote_cache=grpc://127.0.0.1:31094 \
    ${BES:---bes_backend=grpc://127.0.0.1:31094} --extra_execution_platforms=//:linux_rbe --noremote_local_fallback --spawn_strategy=remote \
    --genrule_strategy=remote --jobs=16 --remote_retries=20 --build_event_upload_max_retries=8 ${AUTH:+--remote_header=Authorization=Bearer\ $AUTH --bes_header=Authorization=Bearer\ $AUTH} "$@")
}
AUTH=$token build //:r0 > "$state/first.log" 2>&1 && first=ok || first=failed
check "first remote build" "$first" ok
seconds=$(($(date +%s) - started))
log "from the manifests to the first remote build: $seconds s"
check "under 15 minutes" "$([[ $seconds -lt 900 ]] && echo yes)" yes
(cd "$ws" && bazel --nohome_rc --nosystem_rc --output_base="$ob" clean > /dev/null 2>&1)

# Without the BES, whose upload retries for two minutes before it gives up.
reject() { BES=--bes_backend= AUTH=$1 build --remote_retries=0 //:r1 > "$state/reject.log" 2>&1 && echo built || { grep -qiE 'UNAUTHENTICATED|PERMISSION_DENIED' "$state/reject.log" && echo refused || echo "failed otherwise"; }; }
check "a build without a token" "$(reject "")" refused
check "a build with a wrong token" "$(reject wrong)" refused
check "a worker's token is not a client's" "$(reject "$(secret worker)")" refused
check "the API without a token" "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:31080/api/bes/stats)" 401

selector=$(k get sts ferrisrbe -o jsonpath='{.spec.template.spec.containers[0].env[?(@.name=="FERRIS_LEADER_POD_SELECTOR")].value}')
check "the election's pod selector picks the two replicas" "$(k get pods -l "$selector" -o name | grep -c . || true)" 2
leader() { k get pods -l app.kubernetes.io/component=server,role=leader -o jsonpath='{.items[0].metadata.name}' 2> /dev/null; }
before=$(leader)
(sleep 8; k delete pod "$before" --wait=false > /dev/null) &
rm -f "$state/peak"
(for _ in $(seq 120); do k get deploy ferrisrbe-worker -o jsonpath='{.spec.replicas}{"\n"}' >> "$state/peak" 2> /dev/null; sleep 1; done) &
watcher=$!
AUTH=$token build //... > "$state/leader.log" 2>&1 && survived=yes || survived=no
{ kill "$watcher" && wait "$watcher"; } 2> /dev/null || true
check "the autoscaler adds workers for the queue, up to its maximum" "$(sort -n "$state/peak" | tail -1)" 3
after=$(leader)
check "the build survives its leader going" "$survived" yes
log "leader before $before, after $after"
(cd "$ws" && bazel --nohome_rc --nosystem_rc --output_base="$ob" clean > /dev/null 2>&1)
AUTH=$token build //... > "$state/cached.log" 2>&1 || true
check "a rebuild is served from the remote cache" "$(grep -oE '[0-9]+ remote cache hit' "$state/cached.log" | head -1)" "48 remote cache hit"

for _ in $(seq 90); do [[ $(k get deploy ferrisrbe-worker -o jsonpath='{.spec.replicas}') == 1 ]] && break || sleep 2; done
check "idle, it goes back to its minimum" "$(k get deploy ferrisrbe-worker -o jsonpath='{.spec.replicas}')" 1

asked_after=$(asked)
probe=$(kubectl run probe --image="$seaweed" --image-pull-policy=Never --restart=Never -q --rm -i --command -- sh -c "nslookup probe.${blocked%% *} 2>&1; nslookup kubernetes.default.svc.cluster.local 2>&1 | grep -c Address" 2>&1 || true)
check "questions about the blocked domains while it was installed and used" "$((asked_after - asked_before))" 0
check "the DNS refuses and logs one (control)" "$([[ $(asked) -gt $asked_after ]] && grep -qiE 'NXDOMAIN|can.t resolve|not found' <<< "$probe" && echo yes || echo "no: $probe")" yes
exit $failed
