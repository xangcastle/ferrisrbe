#!/bin/bash
# Runs in a fresh container over the volume watchfs_e2e.sh left: restores the dumped server, then changes files and checks what the server sees and how long its first command takes.
set -uo pipefail
now() { date +%s.%N; }
since() { python3 -c "print(round($(now) - $1, 2))"; }
mode=${MODE:-watchfs}
ws=/vol/ws-$mode
cd "$ws"
ob=$(cat "/vol/output_base-$mode")
if [[ ${CHANGE_BEFORE_RESTORE:-0} == 1 ]]; then
  echo 'genrule(name = "before", outs = ["before.txt"], cmd = "echo 1 > $@")' >> p/0/9/BUILD.bazel
  echo before > p/0/6/before.txt
fi
if [[ ${DROP_CACHES:-0} == 1 ]]; then
  sync && echo 3 > /proc/sys/vm/drop_caches
fi
t=$(now)
if ! criu restore -D "/vol/dump-$mode" --tcp-close --restore-detached --file-locks --ext-unix-sk -o "restore-$mode.log"; then
  echo "$mode: criu restore failed"; grep -iE 'error|inotify|irmap' "/vol/dump-$mode/restore-$mode.log" | tail -5; exit 1
fi
pid=$(cat "$ob/server/server.pid.txt")
printf %s "$(awk '{print $22}' "/proc/$pid/stat")" > "$ob/server/server.starttime"
restore=$(since "$t")
echo "$mode restored in $restore s: inotify fds $(ls -l /proc/$pid/fd | grep -c inotify), watches $(cat /proc/$pid/fdinfo/* 2>/dev/null | grep -c '^inotify wd')"
echo 'genrule(name = "after", outs = ["after.txt"], cmd = "echo 1 > $@")' >> p/0/7/BUILD.bazel
echo new > p/0/8/new.txt
t=$(now)
out=$(bazel build --nobuild //... 2>&1)
a=$(grep -oE "Analyzed .*|Starting local Bazel server|discarding" <<< "$out")
echo "$mode first build after the restore (drop_caches=${DROP_CACHES:-0}): $(since "$t") s | ${a:-FAILED: $(grep -E 'ERROR' <<< "$out" | head -2)}"
echo "$mode sees after the restore: $(bazel query 'p/0/7:after' 2>/dev/null | grep -c '//p/0/7:after') target, $(bazel query 'labels(srcs, //p/0/8:all)' 2>/dev/null | grep -c new.txt) globbed file"
if [[ ${CHANGE_BEFORE_RESTORE:-0} == 1 ]]; then
  echo "$mode sees the change made while dumped: $(bazel query 'p/0/9:before' 2>/dev/null | grep -c '//p/0/9:before') target, $(bazel query 'labels(srcs, //p/0/6:all)' 2>/dev/null | grep -c before.txt) globbed file"
fi
t=$(now)
a=$(bazel build --nobuild //... 2>&1 | grep -oE "Analyzed .*")
echo "$mode second build: $(since "$t") s | $a"
echo v2 > mod/tpl.txt
bazel build //probe:render >/dev/null 2>&1
echo "$mode render after changing the ignored module's file: $(cat bazel-bin/probe/render.txt) (v2 expected)"
t=$(now)
bazel build --nowatchfs //probe:render >/dev/null 2>&1
echo "$mode render with --nowatchfs: $(cat bazel-bin/probe/render.txt) in $(since "$t") s"
echo v3 > mod/tpl.txt
t=$(now)
bazel build //probe:render >/dev/null 2>&1
echo "$mode render back on the rc's watcher after another change: $(cat bazel-bin/probe/render.txt) (v3 expected) in $(since "$t") s"
