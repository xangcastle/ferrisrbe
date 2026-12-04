#!/bin/bash
# As root in podman machine: a warm server is dumped, its workspace and output user root are copied (new inodes and ctimes), and the
# server resumed over the copies; then a file is written in place with the same size. Prints the packages the resumed server
# loaded and the output the write produced.
# Usage: e2e.sh <snapshot> <bazel> <none|bare|bound> [scope]
#   none: no xattrs; bare: user.sha256 holds the digest only; bound: digest || size || mtime_ms (bazel-<version>.patch).
#   scope: what gets xattrs and is copied, workspace or all (workspace and output user root, the default).
# Bazel only reads xattrs a file had when it first saw it, so the output user root is tagged after a first build and a restart.
set -uo pipefail
snapshot=$(realpath "$1")
bazel=$(realpath "$2")
mode=$3
scope=${4:-all}
here=$(dirname "$(realpath "$0")")
x=/var/tmp/ferris-bound-digest-$mode
rm -rf "$x"
mkdir -p "$x/ws" "$x/scratch"
cd "$x/ws"
echo 'module(name = "e2e")' > MODULE.bazel
{
  echo "startup --output_user_root=$x/ub --host_jvm_args=-XX:-UsePerfData"
  [[ $mode != none ]] && echo "startup --unix_digest_hash_attribute_name=user.sha256"
  echo "common --noexperimental_check_external_repository_files"
} > .bazelrc
for n in $(seq 1 300); do
  mkdir -p "p/$n"
  printf 'src-%04d-old\n' "$n" > "p/$n/src.txt"
  echo "genrule(name = 'g', srcs = ['src.txt'], outs = ['o'], cmd = 'cp \$< \$@')" > "p/$n/BUILD.bazel"
done
tag() { [[ $mode == none ]] || python3 "$here/tag.py" "$mode" "$1" user.sha256; }
tag "$x/ws"
fresh() { unshare --pid --fork --mount --mount-proc bash -c "$1"; }
tag_root=""
[[ $scope == all ]] && tag_root="$bazel shutdown; python3 $here/tag.py $mode $x/ub user.sha256; $bazel build //... >/dev/null 2>&1;"
[[ $mode == none ]] && tag_root=""
for attempt in 1 2 3 4 5 6 7 8; do
  fresh "$snapshot reserve-pids >/dev/null; $bazel build //... >/dev/null 2>&1; $tag_root $snapshot checkpoint --scratch $x/scratch $x/ub 2>/dev/null" && break
  echo "dump attempt $attempt failed (CRIU)"
done
mv "$x/ws" "$x/ws.orig" && cp -a "$x/ws.orig" "$x/ws"
if [[ $scope == all ]]; then
  mv "$x/ub" "$x/ub.orig" && cp -a "$x/ub.orig" "$x/ub"
fi
fresh "cd $x/ws
  $snapshot resume --scratch $x/scratch $x/ub 2>&1 | grep -E 'resumed|dropped'
  $bazel build //... 2>&1 | grep -E 'Starting local|Analyzed'
  printf 'src-0001-NEW\n' > p/1/src.txt
  $bazel build //p/1:g >/dev/null 2>&1
  echo \"written in place, same size: the output is \$(cat bazel-bin/p/1/o)\""
