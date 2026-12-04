#!/bin/bash
# Runs in the golden container: a synthetic workspace, a warm server, and its CRIU dump in /vol.
set -euo pipefail
now() { date +%s.%N; }
since() { python3 -c "print(round($(now) - $1, 2))"; }
mkdir -p /vol/ws/defs /vol/ub /vol/rc
cd /vol/ws
echo 'module(name = "eph")' > MODULE.bazel
cat > .bazelrc <<'RC'
startup --output_user_root=/vol/ub --host_jvm_args=-XX:-UsePerfData --max_idle_secs=86400
common --repository_cache=/vol/rc --nobuild_runfile_links
RC
touch defs/BUILD.bazel
cat > defs/defs.bzl <<'BZL'
def pkg(n):
    for i in range(30):
        native.genrule(name = "g%d" % i, outs = ["o%d.txt" % i], cmd = "echo %d > $@" % (n * i))
    native.filegroup(name = "all", srcs = [":g%d" % i for i in range(30)] + native.glob(["*.txt"], allow_empty = True))
BZL
for n in $(seq 1 "${PKGS:-2000}"); do
  d=p/$((n / 100))/$n
  mkdir -p "$d"
  printf 'load("//defs:defs.bzl", "pkg")\npkg(%d)\n' "$n" > "$d/BUILD.bazel"
done
# Like `snapshot reserve-pids`: the server and its threads take PIDs above what a fresh container uses.
echo $(((1 << 20) - 1)) > /proc/sys/kernel/ns_last_pid
passes=(cold warm)
for ((i = 2; i <= ${WARM_PASSES:-1}; i++)); do passes+=("warm$i"); done
for pass in "${passes[@]}"; do
  t=$(now)
  a=$(bazel build --nobuild //... 2>&1 | grep -oE "Analyzed .*")
  echo "golden $pass: $(since "$t") s | $a"
done
ob=$(bazel info output_base 2>/dev/null)
pid=$(cat "$ob/server/server.pid.txt")
echo "golden server: PID $pid, RSS $(awk '/VmRSS/ {print int($2 / 1024)}' "/proc/$pid/status") MB"
rm -rf /vol/dump
mkdir -p /vol/dump
t=$(now)
criu dump -t "$pid" -D /vol/dump --tcp-established --link-remap --file-locks --ext-unix-sk -o dump.log
echo "criu dump: $(since "$t") s, $(du -sh /vol/dump | cut -f1)"
echo "$ob" > /vol/output_base
sync
