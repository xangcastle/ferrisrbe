#!/usr/bin/env bash
# The per-action sandbox against the kind cluster of up.sh (rebuild with reload.sh first, so
# the worker image has bwrap). The same probe actions run twice, with RBE_WORKER_SANDBOX=off
# as a control and with bwrap: network with and without `Network=on`, the service account
# token, the worker's WORKDIR, the worker's environ through /proc, the capabilities left, and
# one action reading another's environ and execution directory while it runs. The probes that
# read the pod run with `Network=on`, which today gets no namespace at all.
# Exits 1 unless the control shows every leak and the sandbox closes them all.
set -uo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

ws="$state/sandbox-ws"
mkdir -p "$ws"
echo 'module(name = "sandbox")' >"$ws/MODULE.bazel"
cat >"$ws/BUILD.bazel" <<'EOF'
platform(name = "linux_rbe", exec_properties = {"OSFamily": "linux"})

ON = {"Network": "on"}

TCP = "{ (exec 3<>/dev/tcp/rbe-cache/9094) 2>/dev/null && echo reached || echo blocked; }"

genrule(name = "net_off", outs = ["net_off.txt"], cmd = TCP + " > $@")

genrule(name = "net_on", outs = ["net_on.txt"], cmd = TCP + " > $@", exec_properties = ON)

genrule(
    name = "token",
    outs = ["token.txt"],
    cmd = "test -e /var/run/secrets/kubernetes.io/serviceaccount/token && echo visible > $@ || echo hidden > $@",
    exec_properties = ON,
)

genrule(name = "workdir", outs = ["workdir.txt"], cmd = "ls -A /workspace | wc -l > $@", exec_properties = ON)

genrule(
    name = "worker_env",
    outs = ["worker_env.txt"],
    cmd = "tr '\\0' '\\n' </proc/1/environ 2>/dev/null | grep -q '^FERRIS_WORKDIR=' && echo readable > $@ || echo denied > $@",
    exec_properties = ON,
)

genrule(name = "caps", outs = ["caps.txt"], cmd = "grep CapEff /proc/self/status | cut -f2 > $@", exec_properties = ON)

genrule(
    name = "victim",
    outs = ["victim.txt"],
    cmd = "echo private > victim-secret; VICTIM_MARK=1 sleep 25; echo done > $@",
    exec_properties = ON,
)

genrule(
    name = "attacker",
    outs = ["attacker.txt"],
    cmd = """
p=
for _ in $$(seq 1 40); do
  for c in /proc/[0-9]*/cmdline; do
    [ "$$(tr '\\0' ' ' <$$c 2>/dev/null)" = "sleep 25 " ] && p=$${c%/cmdline}
  done
  [ -n "$$p" ] && break
  sleep 0.5
done
[ -n "$$p" ] || { echo no-victim > $@; exit 0; }
leaks=
tr '\\0' '\\n' <$$p/environ 2>/dev/null | grep -q '^VICTIM_MARK=' && leaks="$$leaks environ"
cat $$p/cwd/victim-secret >/dev/null 2>&1 && leaks="$$leaks cwd"
cat $$p/root/proc/1/environ >/dev/null 2>&1 && leaks="$$leaks root"
echo "$${leaks:-none}" > $@
""",
    exec_properties = ON,
)
EOF
probes="net_off net_on token workdir worker_env caps attacker"

run_probes() {
  local mode=$1 out="$state/sandbox-$1"
  if [[ $mode == off ]]; then
    k set env deploy/rbe-worker FERRIS_WORKER_SANDBOX- >/dev/null
  else
    k set env deploy/rbe-worker FERRIS_WORKER_SANDBOX=bwrap >/dev/null
  fi
  k rollout status deploy/rbe-worker --timeout=300s >/dev/null
  if [[ $mode != off ]]; then
    grep -m1 'Actions run under' <<<"$(k logs -l app=rbe-worker --tail=-1)" || return 1
  fi
  (cd "$ws" && bazel --output_base="$state/ob-sandbox" build \
    --remote_executor=grpc://127.0.0.1:$LEADER_PORT --remote_cache=grpc://127.0.0.1:$LEADER_PORT \
    --extra_execution_platforms=//:linux_rbe --noremote_local_fallback --spawn_strategy=remote \
    --genrule_strategy=remote --noremote_accept_cached --remote_download_outputs=all \
    --action_env=SANDBOX_RUN="$mode-$RANDOM" \
    --jobs=8 --remote_retries=20 //... >"$state/sandbox-$mode.log" 2>&1) || {
    log "sandbox=$mode: build failed, see $state/sandbox-$mode.log"
    return 1
  }
  mkdir -p "$out"
  local p
  for p in $probes; do
    cat "$ws/bazel-bin/$p.txt" >"$out/$p"
  done
}

got() { tr -d ' \n' <"$state/sandbox-$1/$2"; }

failed=0
expect() {
  local mode=$1 probe=$2 want=$3 have
  have=$(got "$mode" "$probe")
  if [[ $have == "$want" ]]; then
    log "sandbox=$mode $probe: $have"
  else
    log "sandbox=$mode $probe: $have, expected $want"
    failed=1
  fi
}

run_probes off || exit 1
expect off net_off blocked
expect off net_on reached
expect off token visible
expect off worker_env readable
expect off attacker environcwdroot
log "sandbox=off workdir: $(got off workdir) entries, caps $(got off caps)"

run_probes bwrap || exit 1
expect bwrap net_off blocked
expect bwrap net_on reached
expect bwrap token hidden
expect bwrap workdir 1
expect bwrap worker_env denied
expect bwrap caps 0000000000000000
expect bwrap attacker none
exit $failed
