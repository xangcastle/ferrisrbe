# REAPI conformance

There is no RPC-level conformance suite for the Remote Execution API. The
closest thing is [remote-apis-testing](https://gitlab.com/remote-apis-testing/remote-apis-testing),
a matrix that builds a small project with each REAPI client against each
server and records the exit code. FerrisRBE
only supports Bazel, so this directory runs the matrix's Bazel client, with
its flags and version (`matrix.yml` at 575ce53), against the local FerrisRBE:
Bazel 9.2.0 builds `abseil-hello` with a hermetic GCC.

The client sends instance `remote-execution` and the platform
`OSFamily=linux`, `CHROOT=false`. As the matrix servers do, the server accepts
`CHROOT` (`FERRIS_EXTRA_PLATFORM_PROPERTIES`) and the worker declares
`CHROOT=false` among its labels. The matrix runs actions in its `build_env`
image (Ubuntu 26.04 with `build-essential`), so the local worker uses it too:

```bash
bazel run //conformance:run -- worker-image
FERRIS_EXTRA_PLATFORM_PROPERTIES=CHROOT \
  FERRIS_LOCAL_WORKER_LABELS=os=linux,arch=arm64,CHROOT=false \
  FERRIS_LOCAL_WORKER_IMAGE=localhost/ferrisrbe-conformance-worker \
  bazel run --noenable_platform_specific_config //local:up

# in another terminal
bazel run //conformance:run -- bazel
```

`bazel run //conformance:ci` does all of it in one step: it starts the local
FerrisRBE with that worker, waits for the worker to register, runs the Bazel
client and stops both. Cosmos, the monorepo FerrisRBE grew in, runs it in a CI job for every
change to the server's REAPI services.

The images are built for the podman host architecture, and the Bazel client
targets it (`aarch64` on Apple silicon and on the production workers) instead
of the matrix's `x86_64`. Bazel runs with `--noremote_accept_cached`, so
every run executes its actions again. Extra arguments go to Bazel:
`bazel run //conformance:run -- bazel --verbose_failures`.
