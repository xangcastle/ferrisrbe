#!/bin/bash
# What each pod of run.sh does, in the image that holds the foreign repository, what it fetches, Bazel, snapshot and criu. Every pod keeps its
# state under /e2e, with the same paths, as production's pods do under theirs. The last line of a step is `RESULT <what happened>`.
# Usage: steps.sh profile|produce|prefetch|warm|reach|sandbox|client-build|client-reject
set -euo pipefail
export PATH=/opt/ferris:$PATH BAZELISK_HOME=/home/podman/.cache/bazelisk
e=/e2e cache=/e2e/cache root=/e2e/cache/bazel/_bazel_podman ws=/e2e/cache/builds/foreign repo=https://git.e2e.test/foreign
startup=(--output_user_root="$root" --output_base="$root/build" --host_jvm_args=-XX:-UsePerfData --host_jvm_args=-Xmx3g)
common=(--repository_cache=/home/podman/rc --nobuild --keep_going)
export FERRIS_API_URL=http://rbe-cache:8080 FERRIS_ENDPOINT=http://rbe-cache-data:9094 FERRIS_TOKEN_ENV=FERRIS_CI_TOKEN
export FERRIS_CACHE=$cache FERRIS_CENTRAL_DIR=/var/lib/ferris-central FERRIS_CENTRAL_MIN_FREE=${FERRIS_CENTRAL_MIN_FREE:-5G}
export FERRIS_METRICS_DIR=/e2e/metrics CI_JOB_NAME=e2e CI_PROJECT_URL=$repo
as_job() { setpriv --reuid=1000 --regid=1000 --clear-groups --inh-caps=-all --bounding-set=-all --no-new-privs env -u FERRIS_CI_TOKEN HOME=/home/podman USER=podman LOGNAME=podman LANG=C.UTF-8 "$@"; }
result() { echo "RESULT $*"; }

profile() {
  mkdir -p "$root" "$cache/builds"
  chown -R 1000:1000 "$cache"
  as_job git clone -q /opt/repo.git "$ws"
  # The builds that make the profile, and the producer's replays, report with the token in their environment, as CI's do; the resumed server
  # runs without it. It is this cluster's own, made up by run.sh, and dies with it.
  cd "$ws"
  local bad=0 build
  for build in 1 2 3 4 5; do
    as_job FERRIS_CI_TOKEN="$FERRIS_CI_TOKEN" bazel "${startup[@]}" build "${common[@]}" --bes_backend=grpc://rbe-cache:9094 \
      --credential_helper=rbe-cache=/etc/rbe/rbe_credential_helper \
      --build_metadata=JOB_NAME=e2e --build_metadata=REPO_URL="$repo" --build_metadata=BRANCH_NAME=main \
      --build_metadata=COMMIT_SHA="$(git rev-parse HEAD)" $TARGETS > "/e2e/build-$build.log" 2>&1 || { tail -15 "/e2e/build-$build.log"; bad=$((bad + 1)); }
  done
  grep -aE 'Analyzed|ERROR' /e2e/build-1.log | tail -2 || true
  curl -fs -H "Authorization: Bearer $FERRIS_CI_TOKEN" "$FERRIS_API_URL/api/warm-profiles" | jq -c '[.profiles[] | {id, command, bazel}]'
  ((bad == 0)) || { result "$bad of 5 builds failed"; return 1; }
  result "cold $(sed -n 's/.*Elapsed time: \([0-9.]*\)s.*/\1/p' /e2e/build-1.log | tail -1)"
}

produce() {
  mkdir -p "$root" "$FERRIS_METRICS_DIR"
  chown -R 1000:1000 "$cache"
  local rc=0 s
  s=$(date +%s)
  env FERRIS_DIR=/e2e/ferris FERRIS_SCRATCH=/e2e/scratch FERRIS_ORIGINS="$repo" FERRIS_BES_BACKEND=grpc://rbe-cache:9094 FERRIS_IDLE_GC_SECONDS=2 \
    FERRIS_POOL_SIZE=12G unshare --pid --fork --mount --mount-proc snapshot produce --once > /e2e/once.log 2>&1 || rc=$?
  grep -aE 'warming|warmed|dumped|published|pushed image' /e2e/once.log | tail -4 || true
  ((rc == 0)) || { tail -60 /e2e/once.log; result "failed $rc"; return 1; }
  grep -q 'pushed image' /e2e/once.log || { tail -40 /e2e/once.log; result "published nothing"; return 1; }
  result "published in $(($(date +%s) - s)) s"
}

prefetch() {
  local s
  s=$(date +%s)
  mkdir -p /e2e/metrics
  env FERRIS_DIR=/e2e/node FERRIS_SCRATCH=/e2e/prefetch unshare --mount snapshot prefetch e2e > /e2e/prefetch.log 2>&1 || { tail -30 /e2e/prefetch.log; result failed; return 1; }
  grep -aE 'ferris: ' /e2e/prefetch.log | tail -3 || true
  ls /var/lib/ferris-central/*.img > /dev/null 2>&1 || { tail -30 /e2e/prefetch.log; result "no image here"; return 1; }
  result "in place in $(($(date +%s) - s)) s"
}

warm() {
  local ok=0 n
  mkdir -p "$root" /e2e/metrics
  for n in $(seq "$RESUMES"); do
    rm -rf /e2e/job
    if unshare --pid --fork --mount --mount-proc bash -euo pipefail -c "
      export FERRIS_DIR=/e2e/node FERRIS_SCRATCH=/e2e/job
      snapshot job-warm build 2> /e2e/job-warm.log || { cat /e2e/job-warm.log; exit 1; }
      cd \$(cat /e2e/job/workspace)
      setpriv --reuid=1000 --regid=1000 --clear-groups --inh-caps=-all --bounding-set=-all --no-new-privs \
        env -u FERRIS_CI_TOKEN HOME=/home/podman USER=podman LOGNAME=podman LANG=C.UTF-8 bazel ${startup[*]} build ${common[*]} $TARGETS" > /e2e/job.log 2>&1 &&
      ! grep -q 'Starting local Bazel server' /e2e/job.log && grep -q '(0 packages loaded' /e2e/job.log; then
      ok=$((ok + 1))
    else
      echo "resume $n failed:"
      tail -8 /e2e/job.log
    fi
  done
  result "resumed $ok of $RESUMES, warm $(sed -n 's/.*Elapsed time: \([0-9.]*\)s.*/\1/p' /e2e/job.log | tail -1) s"
  ((ok == RESUMES))
}

sandbox() {
  local api=http://rbe-cache:8080/api/sandboxes id state= body n
  body=$(jq -cn --arg targets "$TARGETS" --arg startup "${startup[*]}" --arg common "${common[*]}" \
    --arg repo "$repo" '{job: "e2e", repo: $repo, ref: "main", run_id: "e2e", command: ["bash", "-c", "USE_BAZEL_VERSION=8.9.0 bazel \($startup) build \($common) \($targets)"]}')
  id=$(curl -fsS -X POST -H 'Content-Type: application/json' -d "$body" "$api" | jq -r .id)
  for n in $(seq 300); do
    state=$(curl -fsS "$api/$id" | jq -r .state)
    [[ $state == succeeded || $state == failed ]] && break
    sleep 2
  done
  curl -fsS "$api/$id/log" > /e2e/sandbox.log || true
  grep -aE 'ferris:|Analyzed|ERROR' /e2e/sandbox.log | tail -4 || true
  if [[ $state == succeeded ]] && ! grep -q 'Starting local Bazel server' /e2e/sandbox.log && grep -q '(0 packages loaded' /e2e/sandbox.log; then
    result "warm run succeeded"
  else
    tail -20 /e2e/sandbox.log
    result "run $state"
  fi
}

# What a pod reaches: run.sh runs it under the jobs' network policy, and without it as the control.
reach() {
  local code="" url out=()
  for url in https://github.com http://169.254.169.254/latest/meta-data/ http://rbe-cache:8080/readyz; do
    code=$(curl -s -o /dev/null -m 8 -w '%{http_code}' "$url" || true)
    out+=("$code")
  done
  result "github ${out[0]} metadata ${out[1]} ferris ${out[2]} blocked $(getent hosts "$BLOCKED_HOST" > /dev/null && echo resolves || echo refused)"
}

client_ws() {
  mkdir -p /e2e/ws
  cd /e2e/ws
  echo 'module(name = "clean")' > MODULE.bazel
  echo '8.9.0' > .bazelversion
  python3 - "$RUN" > BUILD.bazel <<'PY'
import sys
print('platform(name = "linux_rbe", exec_properties = {"OSFamily": "linux"})')
for i in range(48):
    print(f'genrule(name = "r{i}", outs = ["r{i}.txt"], cmd = "sleep 2; echo run{sys.argv[1]} {i} > $@")')
PY
}
client() { # token, then arguments
  local token=$1
  shift
  HOME=/home/podman USE_BAZEL_VERSION=8.9.0 bazel --nohome_rc --nosystem_rc --output_base=/e2e/ob build --remote_executor=grpc://rbe-cache:9094 \
    --remote_cache=grpc://rbe-cache:9094 --extra_execution_platforms=//:linux_rbe --noremote_local_fallback --spawn_strategy=remote \
    --genrule_strategy=remote --jobs=16 --remote_retries="${RETRIES:-20}" ${token:+--remote_header=Authorization=Bearer\ $token} "$@"
}
client_build() {
  client_ws
  client "$FERRIS_CI_TOKEN" $TARGETS > /e2e/client.log 2>&1 || { tail -25 /e2e/client.log; result failed; return 1; }
  result "ok $(grep -oE '[0-9]+ remote cache hit' /e2e/client.log | head -1)"
}
client_reject() {
  client_ws
  local out=() token
  for token in "" wrong "$WORKER_TOKEN"; do
    if RETRIES=0 client "$token" //:r1 > /e2e/reject.log 2>&1; then out+=(built); elif grep -qiE 'UNAUTHENTICATED|PERMISSION_DENIED' /e2e/reject.log; then out+=(refused); else
      tail -15 /e2e/reject.log
      out+=(failed-otherwise)
    fi
  done
  out+=("$(curl -s -o /dev/null -w '%{http_code}' http://rbe-cache:8080/api/bes/stats)")
  result "${out[*]}"
}

# A network policy reaches a pod some time after it starts: no foreign code runs before this pod can no longer get out, and none if it can.
shut() {
  local n
  for n in $(seq 60); do
    curl -s -o /dev/null -m 3 https://github.com || return 0
    sleep 1
  done
  result "still reaches the Internet"
  exit 1
}
[[ ${CLOSED:-} != yes ]] || shut

case ${1:?} in
  profile | produce | prefetch | warm | reach | sandbox) "$1" ;;
  client-build) client_build ;;
  client-reject) client_reject ;;
  *) exit 2 ;;
esac
