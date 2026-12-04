#!/bin/bash
# As root: a warm Bazel server is checkpointed, its dump unpacked once, and resumed from those images in a fresh PID namespace, as a pod does.
set -euo pipefail
source "$(dirname "$0")/../workspace.sh"
bazel_version=$({ grep -h "^USE_BAZEL_VERSION=" "$ferris_workspace/.bazeliskrc" 2>/dev/null || cat "$ferris_workspace/.bazelversion"; } | sed "s/^USE_BAZEL_VERSION=//" | head -1)
snapshot=$(realpath "$1")
e=/tmp/ferris-snapshot-e2e
umount -l "$e" 2> /dev/null || true
rm -rf "$e"
# On tmpfs, as once_e2e.sh: CRIU resolves the server's inotify watches through the file system they sit on, and on the
# job pod's overlay root it walked the whole runner image per watch (fsnotify: overlay walk) past its 300 s timeout.
mkdir -p "$e"
mount -t tmpfs -o size=8g tmpfs "$e"
trap 'cd /; umount -l "$e" 2> /dev/null || true' EXIT
mkdir -p "$e/ws/defs" "$e/scratch" "$e/images"
cd "$e/ws"
echo "$bazel_version" > .bazelversion
echo 'module(name = "e2e")' > MODULE.bazel
printf 'startup --output_user_root=%s/ub --host_jvm_args=-XX:-UsePerfData\ncommon --watchfs\n' "$e" > .bazelrc
touch defs/BUILD.bazel
printf 'def pkg(n):\n    for i in range(10):\n        native.genrule(name = "g%%d" %% i, outs = ["o%%d" %% i], cmd = "echo %%d > $@" %% (n * i))\n' > defs/defs.bzl
for n in $(seq 1 200); do
  mkdir -p "p/$n"
  printf 'load("//defs:defs.bzl", "pkg")\npkg(%d)\n' "$n" > "p/$n/BUILD.bazel"
done
fresh() { unshare --pid --fork --mount --mount-proc bash -euo pipefail -c "$1"; }
fresh "'$snapshot' reserve-pids; bazel build --nobuild //...; '$snapshot' checkpoint --scratch $e/scratch $e/ub"
ls "$e"/ub/*/server/criu/*.zst > /dev/null
"$snapshot" unpack "$e/ub" "$e/images"
fresh "'$snapshot' resume --scratch $e/scratch --images $e/images --background $e/ub; bazel build --nobuild //... 2>&1 | tee $e/build.log; echo 'genrule(name = \"after\", outs = [\"after.txt\"], cmd = \"touch \$@\")' >> p/7/BUILD.bazel; bazel build --nobuild //... 2>&1 | tee $e/changed.log; bazel query //p/7:after > $e/seen.log 2>&1"
if grep -q "Starting local Bazel server" "$e/build.log" || ! grep -q "(0 packages loaded" "$e/build.log"; then
  echo "the resumed server was not reused"
  exit 1
fi
if ! grep -q "(1 packages loaded" "$e/changed.log" || ! grep -q "//p/7:after" "$e/seen.log"; then
  echo "the resumed server's file watches missed a BUILD file changed after the resume"
  exit 1
fi
if ls "$e"/ub/*/server/criu > /dev/null 2>&1; then
  echo "the dump was not removed after the resume"
  exit 1
fi
echo "snapshot e2e: resumed from shared images with 0 packages loaded; its watches saw a BUILD file changed after the resume"
cd /
umount -l "$e"
rm -rf "$e"
