#!/usr/bin/env bash
# A remote-apis-testing client against the local FerrisRBE (@ferrisrbe//local:up); see README.md.
# Usage: bazel run @ferrisrbe//conformance:run -- <worker-image|bazel> [bazel args...]
set -euo pipefail

# Versions of matrix.yml at remote-apis-testing 575ce53.
BAZEL_VERSION=9.2.0

module="${BUILD_WORKSPACE_DIRECTORY:?run through bazel run}"
[[ -f $module/conformance/run.sh ]] || module=$module/bazel/rbe
here="$module/conformance"
# Same addressing as local/up.sh: by name from a podman machine VM, over the shared host network otherwise.
if [[ "$(podman info --format '{{.Host.ServiceIsRemote}}')" == true ]]; then
  endpoint="host.containers.internal:${FERRIS_LOCAL_GRPC_PORT:-9094}"
  network=()
else
  endpoint="localhost:${FERRIS_LOCAL_GRPC_PORT:-9094}"
  network=(--network=host)
fi
worker_image="localhost/ferrisrbe-conformance-worker"
client="${1:?usage: run <worker-image|bazel> [bazel args...]}"
shift

image() {
  podman build --quiet --target "$1" --tag "localhost/ferrisrbe-conformance-$1" \
    --build-arg BAZEL_VERSION="$BAZEL_VERSION" \
    "$here" >/dev/null
  echo "localhost/ferrisrbe-conformance-$1"
}

if [[ "$client" != worker-image ]]; then
  running="$(podman inspect --format '{{.ImageName}}' ferrisrbe-local-worker 2>/dev/null || true)"
  if [[ "${running%:latest}" != "$worker_image" ]]; then
    echo "The local worker runs '${running:-nothing}'; the matrix clients expect the toolchain of its build_env:" >&2
    echo "  bazel run //conformance:run -- worker-image" >&2
    echo "  FERRIS_EXTRA_PLATFORM_PROPERTIES=CHROOT FERRIS_LOCAL_WORKER_LABELS=os=linux,arch=arm64,CHROOT=false FERRIS_LOCAL_WORKER_IMAGE=$worker_image bazel run //local:up" >&2
    exit 2
  fi
fi

case "$client" in
  worker-image)
    podman build --quiet --target build_env --tag "$worker_image" "$here" >/dev/null
    echo "$worker_image"
    ;;
  bazel)
    case "$(podman info --format '{{.Host.Arch}}')" in
      arm64) arch=aarch64 ;;
      amd64) arch=x86_64 ;;
      *) echo "unsupported podman arch" >&2; exit 2 ;;
    esac
    exec podman run --rm ${network[@]+"${network[@]}"} \
      -v "$here/clients/bazel:/work:ro,z" -w /work \
      "$(image bazel)" bazel build \
      --lockfile_mode=off \
      --repo_contents_cache= \
      --action_env=BAZEL_DO_NOT_DETECT_CPP_TOOLCHAIN=1 \
      --extra_toolchains="@gcc_toolchain_$arch//:cc_toolchain" \
      --host_platform="//:linux_$arch" \
      --platforms="//:linux_$arch" \
      --extra_execution_platforms="//:linux_$arch" \
      --linkopt=-lstdc++ \
      --linkopt=-lm \
      --remote_instance_name=remote-execution \
      --remote_default_exec_properties=OSFamily=linux \
      --remote_default_exec_properties=CHROOT=false \
      --remote_executor="grpc://$endpoint" \
      --noremote_accept_cached \
      --symlink_prefix=/ \
      "$@" @abseil-hello//:hello_main
    ;;
  *)
    echo "unknown client: $client" >&2
    exit 2
    ;;
esac
