#!/usr/bin/env bash
# Multi-tenancy end to end: Keycloak with two tenants, the server with tenancy
# and auth on, a worker in podman, and Bazel builds as each user. Exits 1 if
# any check fails. KEYCLOAK_HOME is a Keycloak distribution; `bazel run
# //:keycloak` from the repository root leaves one in .keycloak/run.
set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$here/../workspace.sh"
repo=$ferris_workspace
# Built on this machine; build:macos's Apple cc toolchain leaves ring's C objects out of the link.
bzl() { (cd "$repo" && COSMOS_REMOTE=off bazel "$1" --noenable_platform_specific_config "${@:2}"); }
state="${FERRIS_TENANCY_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/ferrisrbe-tenancy}"
kc_home="${KEYCLOAK_HOME:-$repo/.keycloak/run}"
kc_port=18180
grpc_port=19794
http_port=18788
worker=ferrisrbe-tenancy-worker
acme_worker=ferrisrbe-tenancy-acme-worker
realm_url="http://localhost:$kc_port/realms/ferris-test"
# A CONTAINERS_CONF from bazel_env points podman at a file of another checkout.
unset CONTAINERS_CONF

failed=0
check() {
  local name=$1 got=$2 want=$3
  if [[ "$got" == "$want" ]]; then
    echo "PASS $name"
  else
    echo "FAIL $name: got '$got', want '$want'"
    failed=1
  fi
}

# Kills the Bazel server of an output base: `bazel shutdown` would wait for a
# build still waiting on a worker.
kill_bazel() {
  local pid
  pid=$(cat "$1/server/server.pid.txt" 2>/dev/null) && kill -9 "$pid" 2>/dev/null
}

stop() {
  for output_base in "$state"/ob-*; do
    kill_bazel "$output_base"
  done
  podman rm -f "$worker" "$acme_worker" >/dev/null 2>&1 || true
  [[ -n "${server_pid:-}" ]] && kill "$server_pid" 2>/dev/null
  [[ -n "${kc_pid:-}" ]] && kill "$kc_pid" 2>/dev/null
}
trap stop EXIT

[[ -x "$kc_home/bin/kc.sh" ]] || { echo "No Keycloak at $kc_home: run 'bazel run //:keycloak' from $repo once, or set KEYCLOAK_HOME"; exit 2; }
rm -rf "$state" && mkdir -p "$state/bin" "$state/ws"
rsync -a --exclude data "$kc_home/" "$state/kc/"
mkdir -p "$state/kc/data/import" && cp "$here/realm.json" "$state/kc/data/import/"
KC_BOOTSTRAP_ADMIN_USERNAME=admin KC_BOOTSTRAP_ADMIN_PASSWORD=admin \
  "$state/kc/bin/kc.sh" start-dev --http-port "$kc_port" --import-realm >"$state/keycloak.log" 2>&1 &
kc_pid=$!

bzl build ${ferris}//:ferris-server ${ferris}//oci:worker.arm64 >"$state/build.log" 2>&1 || { tail -20 "$state/build.log"; exit 2; }
cp -f "$(bzl info bazel-bin 2>/dev/null)/$ferris_bin/ferris-server" "$state/bin/server"
cp -f "$(bzl info execution_root 2>/dev/null)/$(bzl cquery --output=files ${ferris}//oci:worker.arm64 2>/dev/null)" "$state/bin/worker"

for _ in $(seq 1 90); do curl -sf "$realm_url" >/dev/null && break; sleep 2; done
env RUST_LOG=info FERRIS_BIND_ADDRESS=0.0.0.0 FERRIS_PORT=$grpc_port FERRIS_HTTP_PORT=$http_port \
  FERRIS_CACHE_DIR="$state/server" FERRIS_BES_DATA_DIR="$state/server/bes" \
  FERRIS_GRPC_AUTH_ENABLED=true FERRIS_AUTH_ENABLED=true \
  RBE_KEYCLOAK_URL="http://localhost:$kc_port" RBE_KEYCLOAK_REALM=ferris-test \
  FERRIS_AUTH_REQUIRED_ROLE=ferrisrbe-user \
  FERRIS_TENANT_GROUP_PREFIX=/tenants/ FERRIS_TENANT_OPERATOR_ROLE=ferrisrbe-admin \
  FERRIS_AUTH_STATIC_TOKENS=acme:acme-ci-token FERRIS_AUTH_WORKER_TOKENS=worker-token,acme:acme-worker-token \
  "$state/bin/server" >"$state/server.log" 2>&1 &
server_pid=$!
for _ in $(seq 1 60); do curl -sf "localhost:$http_port/readyz" >/dev/null && break; sleep 1; done
# start_worker <container> <id> <token>
start_worker() {
  podman run -d --name "$1" -v "$state/bin:/app:ro,z" -e RUST_LOG=info -e FERRIS_WORKER_ID="$2" \
    -e FERRIS_SERVER_ENDPOINT="http://host.containers.internal:$grpc_port" \
    -e FERRIS_CAS_ENDPOINT="http://host.containers.internal:$grpc_port" -e FERRIS_WORKER_TOKEN="$3" \
    -e FERRIS_MAX_CONCURRENT=8 -e FERRIS_WORKDIR=/workspace -e FERRIS_WORKER_LABELS=os=linux,arch=arm64 \
    docker.io/library/debian:bookworm-slim /app/worker >/dev/null
  sleep 5
}
start_worker "$worker" tenancy worker-token

token() {
  [[ $1 == acme-ci ]] && { echo acme-ci-token; return; }
  curl -sf -d grant_type=password -d client_id=rbe-test -d username="$1" -d password="$1" \
    "$realm_url/protocol/openid-connect/token" | python3 -c 'import json,sys; print(json.load(sys.stdin)["access_token"])'
}

cd "$state/ws"
echo 8.7.0 >.bazelversion
echo 'bazel_dep(name = "platforms", version = "0.0.11")' >MODULE.bazel
cat >BUILD.bazel <<'EOF'
platform(
    name = "rbe",
    constraint_values = ["@platforms//os:linux", "@platforms//cpu:arm64"],
    exec_properties = {"ISA": "arm-a64", "OSFamily": "linux"},
)
[genrule(name = "t%d" % i, outs = ["t%d.txt" % i], cmd = "echo tenancy-e2e-%d > $@" % i) for i in range(4)]
EOF

# build <who> <run> [flags]: prints how the 4 actions ran ("remote", "hit",
# "refused", or "timeout" when the build does not end within BUILD_TIMEOUT s).
build() {
  local who=$1 run=$2 tok inv log pid
  shift 2
  tok=$(token "$who")
  inv=$(uuidgen | tr A-Z a-z)
  log="$state/$who-$run.log"
  bazel --output_base="$state/ob-$who-$run" build //... --invocation_id="$inv" \
    --remote_executor=grpc://localhost:$grpc_port --bes_backend=grpc://localhost:$grpc_port \
    --remote_header="Authorization=Bearer $tok" --bes_header="Authorization=Bearer $tok" \
    --extra_execution_platforms=//:rbe --noremote_local_fallback --spawn_strategy=remote \
    --genrule_strategy=remote --remote_retries=2 "$@" >"$log" 2>&1 &
  pid=$!
  echo "$inv" >"$state/inv-$who-$run"
  for _ in $(seq 1 "${BUILD_TIMEOUT:-180}"); do
    kill -0 "$pid" 2>/dev/null || break
    sleep 1
  done
  if kill -0 "$pid" 2>/dev/null; then
    kill -INT "$pid"
    kill_bazel "$state/ob-$who-$run"
    echo timeout
    return
  fi
  if grep -q "4 remote cache hit" "$log"; then echo hit
  elif grep -q "4 remote\." "$log"; then echo remote
  elif grep -q INVALID_ARGUMENT "$log"; then echo refused
  else echo "unexpected: $(grep -m1 -E 'processes:|ERROR' "$log")"; fi
}

check "alice (acme) runs the actions" "$(build alice 1)" remote
check "alice is served by acme's cache" "$(build alice 2)" hit
check "bob (globex) does not see acme's cache" "$(build bob 1)" remote
check "a static token of acme shares acme's cache" "$(build acme-ci 1)" hit
check "carol (two tenants) must choose one" "$(build carol 1)" refused
check "carol as globex is served by globex's cache" \
  "$(build carol 2 --remote_instance_name=globex --bes_instance_name=globex)" hit

api() {
  curl -s -o "$state/api.json" -w "%{http_code}" -H "Authorization: Bearer $(token "$1")" "localhost:$http_port$2"
}
field() { python3 -c "import json,sys; d=json.load(open('$state/api.json')); print($1)"; }
sleep 3
api alice /api/builds >/dev/null
check "alice lists acme's 3 builds" "$(field 'd["total"]')" 3
api bob /api/builds >/dev/null
check "bob lists globex's 2 builds" "$(field 'd["total"]')" 2
api olga /api/builds >/dev/null
check "olga (operator) lists all 5" "$(field 'd["total"]')" 5
check "alice cannot read bob's build" "$(api alice "/api/builds/$(cat "$state/inv-bob-1")")" 404
check "bob cannot read alice's log" "$(api bob "/api/builds/$(cat "$state/inv-alice-1")/log")" 404
check "alice cannot list the workers" "$(api alice /api/workers)" 403
check "olga lists the workers" "$(api olga /api/workers)" 200
api alice '/api/targets?limit=10' >/dev/null
check "alice sees acme's 4 targets" "$(field 'sorted({(i.get("tenant"), i["label"]) for i in d["items"]})[0][0], d["total"]')" "acme 4"
api olga '/api/targets?limit=10' >/dev/null
check "olga sees both tenants' targets" "$(field 'd["total"]')" 8

metric() {
  curl -s "localhost:$http_port/metrics" | awk -v series="$1" '$1 == series { print $2 }'
}
check "acme's 4 executions are counted for acme" \
  "$(metric 'rbe_tenant_executions_total{outcome="success",tenant="acme"}')" 4
check "globex's 4 executions are counted for globex" \
  "$(metric 'rbe_tenant_executions_total{outcome="success",tenant="globex"}')" 4

mcp() {
  curl -s -H "Authorization: Bearer $(token "$1")" -H "Content-Type: application/json" \
    -H "Accept: application/json, text/event-stream" \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"$2\",\"arguments\":{}}}" \
    "localhost:$http_port/mcp" | sed 's/^data: //' | python3 -c '
import json, sys
m = json.loads(sys.stdin.read())
print("error" if "error" in m or m.get("result", {}).get("isError") else json.loads(m["result"]["content"][0]["text"]).get("total", "ok"))'
}
check "alice's rbe_builds lists 3" "$(mcp alice rbe_builds)" 3
check "alice may not call rbe_workers" "$(mcp alice rbe_workers)" error
check "olga's rbe_builds lists 5" "$(mcp olga rbe_builds)" 5

# Only a worker bound to acme by its token: acme's actions run there, globex's wait.
podman rm -f "$worker" >/dev/null
start_worker "$acme_worker" acme-worker acme-worker-token
check "alice runs on acme's own worker" "$(build alice 3 --action_env=SALT=bound)" remote
check "bob's actions wait instead of running on acme's worker" \
  "$(BUILD_TIMEOUT=25 build bob 2 --action_env=SALT=bound)" timeout
check "acme's worker ran only alice's 4 actions" \
  "$(podman logs "$acme_worker" 2>&1 | grep -c 'Executing assignment')" 4

exit "$failed"
