#!/usr/bin/env bash
set -euo pipefail

usage() {
  echo "usage: $0 <criu checkout> [commit]" >&2
  echo "Replaces bazel/criu with the paths below of the fork at commit (default: COMMIT in bzl/vendor.bzl), without its make build." >&2
  exit 2
}

[[ $# -ge 1 ]] || usage
here=$(cd "$(dirname "$0")" && pwd)
source_repo=$1
vendor_bzl="$here/bzl/vendor.bzl"
field() { sed -n "s/^$1 = \"\\(.*\\)\"$/\\1/p" "$vendor_bzl"; }
repo=$(field REPO)
branch=$(field BRANCH)
commit=${2:-$(field COMMIT)}
paths=(
  COPYING CREDITS README.md
  compel criu images include soccr
  scripts/protobuf-gen.sh
)
kept=(vendor.sh BUILD.bazel MODULE.bazel README.cosmos.md bzl)

git -C "$source_repo" cat-file -e "$commit^{commit}"
keep=()
for name in "${kept[@]}"; do keep+=(! -name "$name"); done
find "$here" -mindepth 1 -maxdepth 1 "${keep[@]}" -exec rm -rf {} +
git -C "$source_repo" archive "$commit" -- "${paths[@]}" | tar -x -C "$here"
find "$here" -path "$here/bzl" -prune -o \( -name 'Makefile*' -o -name '*.mak' -o -name '*.mk' \) -print0 | xargs -0 rm -f
rm -f "$here"/compel/include/uapi/{asm,common,compel,plugins}
rm -rf "$here/soccr/test"
versions=$(git -C "$source_repo" show "$commit:Makefile.versions")
version_of() { sed -n "s/^$1[[:space:]]*:=[[:space:]]*//p" <<< "$versions"; }
criu_version="$(version_of CRIU_VERSION_MAJOR).$(version_of CRIU_VERSION_MINOR)"
[[ -z $(version_of CRIU_VERSION_SUBLEVEL) ]] || criu_version+=".$(version_of CRIU_VERSION_SUBLEVEL)"
[[ -z $(version_of CRIU_VERSION_EXTRA) ]] || criu_version+=".$(version_of CRIU_VERSION_EXTRA)"
cat > "$vendor_bzl" <<VENDOR
"""The CRIU fork vendored in bazel/criu, written by bazel/criu/vendor.sh."""

REPO = "$repo"
BRANCH = "$branch"
COMMIT = "$(git -C "$source_repo" rev-parse "$commit")"
SOURCE_DATE_EPOCH = $(git -C "$source_repo" log -1 --format=%ct "$commit")
CRIU_VERSION = "$criu_version"
CRIU_GITID = "$(git -C "$source_repo" describe --tags "$commit")"
COMPEL_SO_VERSION = "$(version_of COMPEL_SO_VERSION_MAJOR).$(version_of COMPEL_SO_VERSION_MINOR).$(version_of COMPEL_SO_VERSION_SUBLEVEL)"
VENDOR
echo "bazel/criu now holds $(git -C "$source_repo" log -1 --format='%h %s' "$commit")"
