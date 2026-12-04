#!/bin/bash
# As root: the thread IDs a restored Bazel server hands out, and whether its next dump restores where those IDs are taken. A server restored with the
# PID floor written only afterwards (criu alone, the old order) starts threads at low TIDs, and its dump fails with "Unable to create a thread: -17" in a
# namespace that has a process on one of them, which is what a pod that pulled its image itself has; the same dump restores fine in a quiet namespace.
# snapshot resume writes the floor before the restore, so the threads land above 2^20 and the next dump restores either way. Usage: pids_e2e.sh <snapshot>
set -euo pipefail
source "$(dirname "$0")/../workspace.sh"
bazel_version=$({ grep -h "^USE_BAZEL_VERSION=" "$ferris_workspace/.bazeliskrc" 2>/dev/null || cat "$ferris_workspace/.bazelversion"; } | sed "s/^USE_BAZEL_VERSION=//" | head -1)
snapshot=$(realpath "$1")
floor=$((1 << 20))
e=/tmp/ferris-pids-e2e
umount -l "$e" 2> /dev/null || true
rm -rf "$e"
# On tmpfs, as the other e2e scripts: criu dumping a server whose files sit on the job pod's overlay root did not finish in
# its 300 s there.
mkdir -p "$e"
mount -t tmpfs -o size=8g tmpfs "$e"
trap 'cd /; umount -l "$e" 2> /dev/null || true' EXIT
mkdir -p "$e/ws/defs" "$e/scratch" "$e/images"
cd "$e/ws"
echo "$bazel_version" > .bazelversion
echo 'module(name = "e2e")' > MODULE.bazel
printf 'startup --output_user_root=%s/ub --host_jvm_args=-XX:-UsePerfData --max_idle_secs=86400\n' "$e" > .bazelrc
touch defs/BUILD.bazel
printf 'def pkg(n):\n    for i in range(10):\n        native.genrule(name = "g%%d" %% i, outs = ["o%%d" %% i], cmd = "echo %%d > $@" %% (n * i))\n' > defs/defs.bzl
for n in $(seq 1 200); do
  mkdir -p "p/$n"
  printf 'load("//defs:defs.bzl", "pkg")\npkg(%d)\n' "$n" > "p/$n/BUILD.bazel"
done
fresh() { unshare --pid --fork --mount --mount-proc bash -euo pipefail -c "$1"; }
fail() { echo "pids e2e: $*"; exit 1; }
criu_restore='criu restore --tcp-close --restore-detached --file-locks --ext-unix-sk'

fresh "'$snapshot' reserve-pids; bazel build --nobuild //...; '$snapshot' checkpoint --scratch $e/scratch $e/ub"
ob=$(dirname "$(dirname "$(ls -d "$e"/ub/*/server/criu)")")
cp -a "$ob/server/criu" "$e/dump"
"$snapshot" unpack "$e/ub" "$e/images"
images=$e/images/$(basename "$ob")
again() { rm -rf "$ob/server/criu"; cp -a "$e/dump" "$ob/server/criu"; }

# The old order, criu alone: the floor is not written before the restore, the namespace's counter is where a pull leaves it.
fresh "echo 600 > /proc/sys/kernel/ns_last_pid
  $criu_restore -D $images -W $e/scratch -o restore-old.log
  pid=\$(cat $ob/server/server.pid.txt)
  printf %s \"\$(awk '{print \$22}' /proc/\$pid/stat)\" > $ob/server/server.starttime
  bazel build --nobuild //... > /dev/null 2>&1
  ls /proc/\$pid/task | awk -v f=$floor '\$1 < f' | sort -n > $e/low-tids
  echo \"old order: \$(wc -l < $e/low-tids) threads below the floor, first \$(head -1 $e/low-tids)\"
  if '$snapshot' checkpoint --scratch $e/scratch $e/ub 2> $e/refused.log; then echo 'checkpoint dumped a server with threads below the floor'; exit 1; fi
  grep -q 'threads below PID' $e/refused.log || { cat $e/refused.log; exit 1; }
  echo \"old order: checkpoint refused the server, \$(grep -o 'has [0-9]* threads below PID [0-9]*' $e/refused.log)\"
  mkdir -p $e/dump-old
  criu dump -t \$pid -D $e/dump-old --tcp-established --link-remap --file-locks --ext-unix-sk -o dump.log"
[[ -s $e/low-tids ]] || fail "a server restored before the floor was written should have started threads below it"
tid=$(head -1 "$e/low-tids")

# A pod that pulled its image itself: hundreds of PIDs used, and a process sitting on one of the server's TIDs.
fresh "echo $((tid - 1)) > /proc/sys/kernel/ns_last_pid
  sleep infinity & [[ \$! == $tid ]] || { echo \"the sleeper took PID \$! instead of $tid\"; exit 1; }
  if $criu_restore -D $e/dump-old -W $e/scratch -o restore-taken.log 2> /dev/null; then echo 'restored over a taken TID'; exit 1; fi
  grep -q 'Unable to create a thread: -17' $e/scratch/restore-taken.log || { grep -i error $e/scratch/restore-taken.log | tail -3; exit 1; }
  echo \"old order, TID $tid taken: restore failed with -17, as in production\"
  kill %1"
# A pod that found the image prefetched: a handful of PIDs, the TID is free.
fresh "$criu_restore -D $e/dump-old -W $e/scratch -o restore-quiet.log
  pid=\$(cat $ob/server/server.pid.txt)
  echo \"old order, quiet namespace: the same dump restored as PID \$pid\"
  kill -KILL \$pid"

# snapshot resume: the floor is written before the restore, from the same counter a pull leaves.
again
fresh "echo 600 > /proc/sys/kernel/ns_last_pid
  '$snapshot' resume --scratch $e/scratch $e/ub
  pid=\$(cat $ob/server/server.pid.txt)
  bazel build --nobuild //... > /dev/null 2>&1
  ls /proc/\$pid/task | awk -v f=$floor '\$1 < f' > $e/low-tids-fixed
  echo \"snapshot resume: \$(wc -l < $e/low-tids-fixed) threads below the floor, \$(ls /proc/\$pid/task | wc -l) in all\"
  '$snapshot' checkpoint --scratch $e/scratch $e/ub"
[[ -s $e/low-tids-fixed ]] && fail "snapshot resume let the server start threads below the floor"
fresh "echo $((tid - 1)) > /proc/sys/kernel/ns_last_pid
  for i in \$(seq 1 50); do sleep infinity & done
  '$snapshot' resume --scratch $e/scratch $e/ub
  bazel build --nobuild //... 2>&1 | grep -oE 'Analyzed .*' | tee $e/fixed.log
  kill \$(jobs -p)"
grep -q "(0 packages loaded" "$e/fixed.log" || fail "the server dumped after a snapshot resume did not come back warm over 50 live processes"
echo "pids e2e: a restore before the floor leaves threads at low TIDs (first $tid) and its dump fails with -17 where that TID is taken; snapshot resume keeps every thread above $floor"
cd /
umount -l "$e"
rm -rf "$e"
