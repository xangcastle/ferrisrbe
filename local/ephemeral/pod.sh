#!/bin/bash
# Runs in a fresh container (its own PID and network namespaces) over a variant of the golden volume at /vol.
set -uo pipefail
now() { date +%s.%N; }
since() { python3 -c "print(round($(now) - $1, 2))"; }
cd /vol/ws
ob=$(cat /vol/output_base)
t=$(now)
if ! criu restore -D /vol/dump --tcp-close --restore-detached --file-locks --ext-unix-sk -o "restore-$LABEL.log"; then
  echo "$LABEL: criu restore failed"
  exit 1
fi
pid=$(cat "$ob/server/server.pid.txt")
# Like `snapshot resume`: the client compares this byte for byte with field 22 of /proc/<pid>/stat.
printf %s "$(awk '{print $22}' "/proc/$pid/stat")" > "$ob/server/server.starttime"
restore=$(since "$t")
t=$(now)
a=$(bazel build --nobuild //... 2>&1 | grep -oE "Analyzed .*|Starting local Bazel server")
echo "$LABEL: restore $restore s | first build $(since "$t") s | $a"
echo "# changed" >> p/0/7/BUILD.bazel
t=$(now)
a=$(bazel build --nobuild //... 2>&1 | grep -oE "Analyzed .*")
echo "$LABEL: after a BUILD change $(since "$t") s | $a"
