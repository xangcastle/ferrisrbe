#!/bin/bash
# Runs in a privileged container: whether a Bazel server dumped with --watchfs comes back with its inotify watches and sees the files changed after the restore, without the full scan a resumed server does otherwise.
set -euo pipefail
now() { date +%s.%N; }
since() { python3 -c "print(round($(now) - $1, 2))"; }
mode=${MODE:-watchfs}
ws=/vol/ws-$mode
rm -rf "$ws" "/vol/ub-$mode" "/vol/dump-$mode"
mkdir -p "$ws/defs" "/vol/ub-$mode" "/vol/dump-$mode" /vol/rc
cd "$ws"
echo 'module(name = "eph")' > MODULE.bazel
# A module in a .bazelignore directory reached through local_path_override, as cosmos reaches bazel/kubernetes or the pruner:
# the inotify watcher skips ignored directories, so a change there must be caught some other way.
mkdir -p mod probe
echo 'module(name = "mod")' > mod/MODULE.bazel
echo 'exports_files(["tpl.txt"])' > mod/BUILD.bazel
echo v1 > mod/tpl.txt
printf 'bazel_dep(name = "mod")\nlocal_path_override(module_name = "mod", path = "mod")\n' >> MODULE.bazel
echo mod > .bazelignore
echo 'genrule(name = "render", srcs = ["@mod//:tpl.txt"], outs = ["render.txt"], cmd = "cp $< $@")' > probe/BUILD.bazel
cat > .bazelrc <<RC
startup --output_user_root=/vol/ub-$mode --host_jvm_args=-XX:-UsePerfData --max_idle_secs=86400
common --repository_cache=/vol/rc --nobuild_runfile_links
RC
[[ $mode == watchfs ]] && echo 'common --watchfs' >> .bazelrc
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
echo $(((1 << 20) - 1)) > /proc/sys/kernel/ns_last_pid
for pass in cold warm; do
  t=$(now)
  a=$(bazel build --nobuild //... 2>&1 | grep -oE "Analyzed .*")
  echo "$mode golden $pass: $(since "$t") s | $a"
done
bazel build //probe:render >/dev/null 2>&1
echo "$mode golden render of the ignored module's file: $(cat bazel-bin/probe/render.txt)"
ob=$(bazel info output_base 2>/dev/null)
pid=$(cat "$ob/server/server.pid.txt")
echo "$mode server: PID $pid, inotify fds $(ls -l /proc/$pid/fd | grep -c inotify), watches $(cat /proc/$pid/fdinfo/* 2>/dev/null | grep -c '^inotify wd')"
t=$(now)
if ! criu dump -t "$pid" -D "/vol/dump-$mode" --tcp-established --link-remap --file-locks --ext-unix-sk -o dump.log; then
  echo "$mode: criu dump failed"; grep -iE 'error|inotify|irmap' "/vol/dump-$mode/dump.log" | tail -5; exit 1
fi
echo "$mode criu dump: $(since "$t") s, $(du -sh "/vol/dump-$mode" | cut -f1), irmap/inotify lines: $(grep -ciE 'irmap|inotify' "/vol/dump-$mode/dump.log")"
echo "$ob" > "/vol/output_base-$mode"
sync
