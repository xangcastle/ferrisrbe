#!/bin/bash
# As root in podman machine: builds Bazel <version> with bazel-<version>.patch in a debian:bookworm container, as a non-root user,
# into <dir>/bazel-<version>-bound. The official binary of the same version builds it. Usage: build.sh <version> <dir>
set -euo pipefail
version=$1
dir=$(realpath "$2")
here=$(dirname "$(realpath "$0")")
cd "$dir"
[[ -x bazel-$version-linux-arm64 ]] || curl -fsSL -o "bazel-$version-linux-arm64" "https://github.com/bazelbuild/bazel/releases/download/$version/bazel-$version-linux-arm64"
chmod +x "bazel-$version-linux-arm64"
[[ -d bazel-$version ]] || curl -fsSL "https://codeload.github.com/bazelbuild/bazel/tar.gz/refs/tags/$version" | tar xz
cp "$here/bazel-$version.patch" bound.patch
podman run --rm -v "$dir:/w" -e VERSION="$version" docker.io/library/debian:bookworm bash -euo pipefail -c '
  apt-get update -qq
  apt-get install -y -qq build-essential python3 zip unzip git patch >/dev/null
  useradd -m builder
  cd /w/bazel-$VERSION
  grep -q boundDigest src/main/java/com/google/devtools/build/lib/unix/UnixFileSystem.java || patch -p1 < /w/bound.patch
  chown -R builder /w
  su builder -c "/w/bazel-$VERSION-linux-arm64 --output_user_root=/w/ub --host_jvm_args=-Xmx3g build -c opt --jobs=4 \
    --local_resources=memory=HOST_RAM*.5 --stamp --embed_label=$VERSION-bound //src:bazel"
  cp bazel-bin/src/bazel /w/bazel-$VERSION-bound'
"$dir/bazel-$version-bound" --version
