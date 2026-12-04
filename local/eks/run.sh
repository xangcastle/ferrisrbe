#!/usr/bin/env bash
# Spike 1B (PLAN-FERRIS-SPIKES, step 5): installs FerrisRBE in a clean cluster, and checks what its criterion asks. It builds remotely in under
# 15 minutes, refuses what has no token, survives a leader change, asks nothing of a Cosmos host, and warms a foreign repository: the producer
# on one node, then `prefetch` and `job-warm` on another. It installs the Helm chart (../../chart, values.yaml), whose leader launches the
# producer and the prefetch Jobs from the chart's templates. The same chart and steps run in kind first, which costs nothing.
#
# Usage: run.sh kind|eks          (kind makes its cluster; eks needs `../aws-spike/spike.sh eks --yes` first)
#        run.sh images kind|eks   builds and loads or pushes the images, once, as their time is not part of the criterion
#        run.sh down kind
#
# The warming is measured on a new installation: the producer has nothing to publish on one that already holds the image, and prefetch finds it.
# Under kind the nodes need `podman update --pids-limit -1`, done here: podman's 2048 processes do not fit a JVM next to the node's own. The
# control plane takes workloads there, so two nodes, the least a producer on one and the jobs on another need, fit the Mac's disk.
#
# ../foreign/measure.sh must have fetched the repository (NAME, skylib) with DEPTH=4, and ~/.cache/ferris-eks/bin hold snapshot and criu for
# linux/arm64. It writes to ~/.cache/ferris-eks and to the cluster's own namespace, and never uses the current kubeconfig.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source "$here/../workspace.sh"
repo=$ferris_workspace
state=${FERRIS_EKS_DIR:-$HOME/.cache/ferris-eks}
name=${NAME:-skylib} targets=${TARGETS:-//...} version=${BAZEL_VERSION:-8.9.0} resumes=${RESUMES:-20}
cluster=ferris-spike region=us-east-1
blocked=${FERRIS_BLOCKED_DOMAINS:-blocked.invalid}
mkdir -p "$state/bin" "$state/logs"
export KIND_EXPERIMENTAL_PROVIDER=podman AWS_PAGER='' AWS_DEFAULT_REGION=$region
unset CONTAINERS_CONF
# Rootful, as the warming pods make block devices.
export CONTAINER_CONNECTION=podman-machine-default-root
command=${1:?kind, eks, images or down}
case $command in
  kind | eks) mode=$command ;;
  images | down) mode=${2:?kind or eks} ;;
  *) echo "unknown command $command" >&2; exit 2 ;;
esac
[[ $mode == kind || $mode == eks ]] || { echo "kind or eks" >&2; exit 2; }
export KUBECONFIG=$state/kubeconfig-$mode
log() { echo "[$(date +%H:%M:%S)] $*"; }
k() { kubectl -n ferris "$@"; }
kubectl patch --help 2> /dev/null | grep -q -- --patch-file || { echo "$(command -v kubectl) is too old: put a recent kubectl first in PATH" >&2; exit 2; }
failed=0
check() { if [[ $2 == "$3" ]]; then log "ok: $1: $2"; else log "FAIL: $1: $2, expected $3"; failed=1; fi; }

if [[ $command == down ]]; then
  [[ $mode == kind ]] || { echo "the EKS cluster goes with ../aws-spike/spike.sh down eks" >&2; exit 2; }
  kind delete cluster --name "$cluster"
  exit
fi

if [[ $mode == eks ]]; then
  account=$(aws sts get-caller-identity --query Account --output text)
  registry=$account.dkr.ecr.$region.amazonaws.com/ferris-spike
  server=$registry/server:latest worker=$registry/worker:latest runner=$registry/runner:latest
else
  server=docker.io/ferrisrbe/server:latest worker=docker.io/ferrisrbe/worker:latest runner=localhost/ferris-spike-runner:latest
  seaweed=docker.io/chrislusf/seaweedfs:latest
fi

images() {
  local bin dir image archive
  (cd "$repo" && COSMOS_REMOTE=${COSMOS_REMOTE:-off} bazel build --noenable_platform_specific_config ${ferris}//oci:server.arm64.image.load ${ferris}//oci:worker.arm64.image.load --output_groups=+tarball --remote_download_regex='.*/tarball[.]tar' > "$state/logs/images.log" 2>&1)
  bin=$(cd "$repo" && COSMOS_REMOTE=${COSMOS_REMOTE:-off} bazel info --noenable_platform_specific_config bazel-bin 2> /dev/null)/$ferris_bin/oci
  dir=/var/ferris-foreign/$name
  for image in snapshot criu; do [[ -x $state/bin/$image ]] || { echo "no $state/bin/$image" >&2; exit 1; }; done
  cp "$here/steps.sh" "$here/credential_helper" "$state/bin/"
  # shellcheck source=/dev/null
  source "$here/../foreign/net.sh"
  # The foreign repository's data is already on the podman VM: the image is built there, from its directories.
  vm bash -c "rm -rf $dir/image; mkdir -p $dir/image/bin $dir/image/home/.cache; cp -a $dir/home/rc $dir/image/home/rc; cp -a $dir/home/.cache/bazelisk $dir/image/home/.cache/bazelisk;
    git -c safe.directory='*' clone -q --bare $dir/src $dir/image/repo.git
    cd $dir/image/repo.git && git -c safe.directory='*' update-ref refs/heads/main HEAD && git symbolic-ref HEAD refs/heads/main
    if [ -f $dir/src/MODULE.bazel.lock ] && ! git -c safe.directory='*' cat-file -e HEAD:MODULE.bazel.lock 2> /dev/null; then
      rm -rf $dir/lock && git -c safe.directory='*' clone -q $dir/image/repo.git $dir/lock && cp $dir/src/MODULE.bazel.lock $dir/lock/ && cd $dir/lock && git add -f MODULE.bazel.lock &&
        git -c user.name=harness -c user.email=harness@local commit -qm lock && git -c safe.directory='*' push -q origin HEAD:main && rm -rf $dir/lock && echo 'the harness added MODULE.bazel.lock'
    fi"
  tar -C "$state" -cf - bin | env -u CONTAINERS_CONF podman machine ssh -- sudo tar -xf - -C "$dir/image" 2> /dev/null
  tar -C "$here" -cf - Containerfile | env -u CONTAINERS_CONF podman machine ssh -- sudo tar -xf - -C "$dir/image" 2> /dev/null
  pod build -q -t localhost/ferris-spike-runner:latest "$dir/image" > /dev/null
  vm rm -rf "$dir/image"
  if [[ $mode == kind ]]; then
    for image in server worker; do kind load image-archive "$bin/$image.arm64.image.load/tarball.tar" --name "$cluster" > /dev/null 2>&1; done
    pod image exists "$seaweed" || pod pull -q "$seaweed" > /dev/null
    for image in "$runner" "$seaweed"; do
      archive=$state/image.tar
      podman save -q -o "$archive" "$image"
      kind load image-archive "$archive" --name "$cluster" > /dev/null 2>&1
      rm -f "$archive"
    done
    return
  fi
  aws ecr get-login-password | podman login --username AWS --password-stdin "${registry%%/*}" > /dev/null
  for image in server worker; do
    archive=$(podman load -q -i "$bin/$image.arm64.image.load/tarball.tar" | awk '{print $NF}' | tail -1)
    podman push -q "$archive" "docker://$registry/$image:latest"
  done
  podman push -q localhost/ferris-spike-runner:latest "docker://$runner"
  podman logout "${registry%%/*}" > /dev/null
}

if [[ $mode == kind ]]; then
  podman container exists "$cluster-control-plane" || kind create cluster --name "$cluster" --config "$here/kind-cluster.yaml" > "$state/logs/kind.log" 2>&1
  for node in control-plane worker; do podman update --pids-limit -1 "$cluster-$node" > /dev/null 2>&1; done
  kind get kubeconfig --name "$cluster" > "$KUBECONFIG"
  kubectl taint nodes --all node-role.kubernetes.io/control-plane- > /dev/null 2>&1 || true
else
  aws eks update-kubeconfig --name "$cluster" --kubeconfig "$KUBECONFIG" > /dev/null
fi
[[ $command != images ]] || { images; exit; }

# The cluster's DNS refuses Cosmos's names and logs every question, so nothing can be asked of them and whatever tries is seen.
kubectl -n kube-system get cm coredns -o json | python3 -I -c '
import json, sys
core = json.load(sys.stdin)["data"]["Corefile"]
if "ferris-clean" not in core:
    zones = "".join("template ANY ANY %s {\n           rcode NXDOMAIN\n        }\n        " % z for z in sys.argv[1].split())
    core = core.replace("    errors\n", "    # ferris-clean\n    errors\n    log\n    " + zones, 1)
print(json.dumps({"data": {"Corefile": core}}))' "$blocked" > "$state/coredns.json"
kubectl -n kube-system patch cm coredns --type merge --patch-file "$state/coredns.json" > /dev/null
kubectl -n kube-system rollout restart deploy/coredns > /dev/null
kubectl -n kube-system rollout status deploy/coredns --timeout=180s > /dev/null
asked() { kubectl -n kube-system logs -l k8s-app=kube-dns --tail=-1 2> /dev/null | grep -cE "$(tr ' ' '|' <<< "$blocked")" || true; }

# The tokens are this run's own; the bucket's credentials are the service account's role on EKS.
kubectl create namespace ferris --dry-run=client -o yaml | kubectl apply -f - > /dev/null
k get secret ferris-tokens > /dev/null 2>&1 ||
  k create secret generic ferris-tokens --from-literal=client="$(openssl rand -hex 24)" --from-literal=worker="$(openssl rand -hex 24)" --from-literal=readonly="$(openssl rand -hex 24)" > /dev/null
kubectl apply -f "$here/policy.yaml" > /dev/null
chart=(-f "$here/values.yaml" --set server.image.repository="${server%:*}" --set worker.image.repository="${worker%:*}" --set runner.image.repository="${runner%:*}")
nodes=($(kubectl get nodes -o jsonpath='{range .items[*]}{.metadata.name}{" "}{.spec.taints[?(@.key=="node-role.kubernetes.io/control-plane")].key}{"\n"}{end}' | awk 'NF==1 {print $1}'))
((${#nodes[@]} >= 2)) || { log "FAIL: needs two nodes"; exit 1; }
kubectl label node "${nodes[0]}" ferris-e2e=producer --overwrite > /dev/null
kubectl label node "${nodes[1]}" ferris-e2e=ci --overwrite > /dev/null
if [[ $mode == eks ]]; then
  kubectl apply -f "$here/storage.yaml" > /dev/null
  chart+=(--set s3.bucket="ferris-spike-$account" --set s3.prefix=ferris/ --set s3.region="$region" --set server.persistence.storageClass=ferris-gp3
    --set server.serviceAccount.create=false --set server.serviceAccount.name=rbe-cache)
else
  k create secret generic ferris-s3 --from-literal=AWS_ACCESS_KEY_ID=local --from-literal=AWS_SECRET_ACCESS_KEY=local --dry-run=client -o yaml | k apply -f - > /dev/null
  kubectl apply -n ferris -f "$here/../clean/seaweedfs.yaml" > /dev/null
  k rollout status deploy/seaweedfs --timeout=180s > /dev/null
  for _ in $(seq 30); do k exec deploy/seaweedfs -- sh -c 'echo "s3.bucket.create -name ferris" | weed shell' 2>&1 | grep -qiE 'created|exist' && break || sleep 2; done
  chart+=(--set s3.bucket=ferris --set s3.prefix=ferris/ --set s3.region=us-east-1 --set s3.endpoint=http://seaweedfs:8333 --set s3.allowHttp=true
    --set s3.virtualHostedStyle=false --set s3.existingSecret=ferris-s3)
fi

asked_before=$(asked)
started=$(date +%s)
helm upgrade --install ferrisrbe "$here/../../chart" -n ferris "${chart[@]}" --wait --timeout=600s > /dev/null

# A step of steps.sh as a Job on a node (any, when empty). The result is its RESULT line.
run=$RANDOM$RANDOM
job() { # name, step, node, closed, privileged, then env pairs
  local job=$1-$run step=$2 node=$3 closed=$4 privileged=$5
  shift 5
  python3 -I - "$job" "$step" "$node" "$closed" "$privileged" "$runner" "$@" <<'PY' | kubectl apply -f - > /dev/null
import json, sys
job, step, node, closed, privileged, image, *pairs = sys.argv[1:]
secret = lambda key: {"secretKeyRef": {"name": "ferris-tokens", "key": key}}
env = [{"name": "FERRIS_CI_TOKEN", "valueFrom": secret("client")}, {"name": "WORKER_TOKEN", "valueFrom": secret("worker")},
       {"name": "POD_NAME", "valueFrom": {"fieldRef": {"fieldPath": "metadata.name"}}}]
env += [{"name": "CLOSED", "value": closed}]
env += [dict(zip(("name", "value"), pair.split("=", 1))) for pair in pairs]
if step != "client-reject":
    env = [e for e in env if e["name"] != "WORKER_TOKEN"]
spec = {"restartPolicy": "Never", "automountServiceAccountToken": False, "containers": [{
    "name": "step", "image": image, "imagePullPolicy": "IfNotPresent", "command": ["/opt/ferris/steps.sh", step], "env": env,
    "securityContext": {"privileged": privileged == "yes", "runAsUser": 0},
    "volumeMounts": [{"name": "e2e", "mountPath": "/e2e"}]}],
    "volumes": [{"name": "e2e", "emptyDir": {}}]}
if privileged == "yes":
    spec["volumes"] += [{"name": "dev", "hostPath": {"path": "/dev"}},
                        {"name": "central", "hostPath": {"path": "/var/lib/ferris-central", "type": "DirectoryOrCreate"}}]
    spec["containers"][0]["volumeMounts"] += [{"name": "dev", "mountPath": "/dev"}, {"name": "central", "mountPath": "/var/lib/ferris-central"}]
if node:
    spec["nodeName"] = node
labels = {"app": "ferris-spike-step", "closed": "true" if closed == "yes" else "false"}
print(json.dumps({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": job, "namespace": "ferris"}, "spec": {
    "backoffLimit": 0, "template": {"metadata": {"labels": labels}, "spec": spec}}}))
PY
}
finish() { # name, seconds: waits, saves its log and prints its result
  local job=$1-$run i state_of=
  for i in $(seq $(($2 / 3))); do
    state_of=$(k get job "$job" -o jsonpath='{.status.succeeded}{"/"}{.status.failed}' 2> /dev/null)
    [[ $state_of == / ]] || break
    sleep 3
  done
  k logs "job/$job" > "$state/logs/$mode-$1.log" 2>&1 || true
  grep '^RESULT ' "$state/logs/$mode-$1.log" | tail -1 | sed 's/^RESULT //' | grep . || echo "no result ($state_of)"
}
step() { # seconds, then what job takes
  local seconds=$1
  shift
  job "$@"
  finish "$1" "$seconds"
}

first=$(step 600 first client-build "" no no "RUN=$run" "TARGETS=//:r0")
check "first remote build" "${first%% *}" ok
seconds=$(($(date +%s) - started))
log "from the manifests to the first remote build: $seconds s"
check "under 15 minutes" "$([[ $seconds -lt 900 ]] && echo yes)" yes
check "no token, a wrong one, a worker's, and the API without one" "$(step 400 reject client-reject "" no no "RUN=$run")" "refused refused refused 401"

leader() { k get pods -l app.kubernetes.io/component=server,role=leader -o jsonpath='{.items[0].metadata.name}' 2> /dev/null; }
before=$(leader)
job leader client-build "" no no "RUN=$run" "TARGETS=//..."
# The job's pod has to pull its image first: the leader goes once it builds.
for _ in $(seq 100); do k get pods -l "job-name=leader-$run" -o jsonpath='{.items[0].status.phase}' 2> /dev/null | grep -q Running && break || sleep 2; done
sleep 12
k delete pod "$before" --wait=false > /dev/null
survived=$(finish leader 600)
check "a build survives its leader going" "${survived%% *}" ok
check "another replica leads" "$([[ $(leader) != "$before" ]] && echo yes)" yes
k rollout status sts/rbe-cache --timeout=600s > /dev/null
check "a rebuild is served from the remote cache" "$(step 400 cached client-build "" no no "RUN=$run" "TARGETS=//...")" "ok 48 remote cache hit"

asked_used=$(asked)
check "questions about the blocked domains while it was installed and used" "$((asked_used - asked_before))" 0

# Warming: what the closed pods may reach, with an open one as the control, then the producer and the jobs on different nodes.
check "the jobs' pods reach FerrisRBE and nothing else" "$(step 300 reach reach "" yes no "BLOCKED_HOST=probe.${blocked%% *}")" "github 000 metadata 000 ferris 200 blocked refused"
open=$(step 300 reach-open reach "" no no "BLOCKED_HOST=probe.${blocked%% *}")
check "control: an open pod reaches GitHub" "$(awk '{print $2}' <<< "$open")" 200
log "an open pod: $open"
asked_probed=$(asked)
check "control: the DNS logs a question about one" "$([[ $asked_probed -gt $asked_used ]] && echo yes)" yes
env_warm=("TARGETS=$targets" "USE_BAZEL_VERSION=$version" "RESUMES=$resumes")
cold=$(step 900 profile profile "" yes no "${env_warm[@]}")
check "the foreign repository builds cold" "${cold%% *}" cold
launched() {
  local i job=
  for i in $(seq $(($2 / 3))); do
    job=$(k get jobs -l "app.kubernetes.io/component=$1" -o jsonpath='{range .items[?(@.status.succeeded)]}{.metadata.name}{"\n"}{end}{range .items[?(@.status.failed)]}{.metadata.name}{" failed\n"}{end}' 2> /dev/null | head -1)
    [[ -z $job ]] || break
    sleep 3
  done
  [[ -n $job ]] || { echo "no $1 job ended"; return; }
  k logs "job/${job%% *}" > "$state/logs/$mode-$1.log" 2>&1 || true
  echo "${job#* }" | grep -q failed && echo failed || echo succeeded
}
started_warm=$(date +%s)
published=$(launched snapshot-producer 1800)
check "the leader's producer job publishes a warm image" "$published $(grep -c 'pushed image' "$state/logs/$mode-snapshot-producer.log")" "succeeded 1"
check "it ran on the producer node" "$(k get pods -l app.kubernetes.io/component=snapshot-producer -o jsonpath='{.items[0].spec.nodeName}')" "${nodes[0]}"
log "producer: $(($(date +%s) - started_warm)) s from the profile"
placed=$(launched snapshot-prefetch 900)
check "the leader's prefetch job leaves it on the CI node" "$placed $(k get pods -l app.kubernetes.io/component=snapshot-prefetch -o jsonpath='{.items[0].spec.nodeName}')" "succeeded ${nodes[1]}"
resumed=$(step 1800 warm warm "${nodes[1]}" yes yes "${env_warm[@]}")
check "the jobs resume the server there" "${resumed%%,*}" "resumed $resumes of $resumes"
log "cold: ${cold#cold } s, $resumed"

check "questions about Cosmos hosts while it warmed" "$(($(asked) - asked_probed))" 0

helm upgrade ferrisrbe "$here/../../chart" -n ferris "${chart[@]}" --set auth.enabled=false --set sandboxes.enabled=true \
  --set sandboxes.nodeSelector.ferris-e2e=ci --wait --timeout=600s > /dev/null
check "a run in a sandbox resumes the warm server on the CI node" "$(step 900 sandbox sandbox "" no no "${env_warm[@]}")" "warm run succeeded"
k get pods -l app.kubernetes.io/component=server -o jsonpath='{range .items[*]}{.metadata.name} restarts {.status.containerStatuses[0].restartCount}{"\n"}{end}'
exit $failed
