# Local FerrisRBE

The server on this machine and a Linux worker in podman, to reproduce a
worker bug and check its fix before anything is deployed.

Labels and paths here are this module's: run them from its root. Inside
Cosmos the module is `bazel/rbe` and its labels take the `@ferrisrbe` prefix
(`bazel run @ferrisrbe//local:up` from the repository root); the scripts find
which of the two they run in (`local/workspace.sh`).

```bash
bazel run --noenable_platform_specific_config //local:up   # Ctrl-C stops both
```

On a Mac the flag keeps `build:macos`'s Apple cc toolchain off the server: it
leaves ring's C objects out of the link. The worker cross-compiles with the
hermetic LLVM toolchain of the root module.

Then build what failed from the workspace that failed, with every action on
that worker: `--remote_executor=grpc://localhost:9094` and an execution
platform for `linux/arm64`, a separate output base, and
`--noremote_accept_cached` so nothing comes from the cache:

```bash
bazel --output_base=$HOME/.cache/ferrisrbe-local/output_base \
  build --config=rbe-local --noremote_accept_cached --keep_going //your:target
```

- The server listens on `0.0.0.0:9094` (gRPC) and `:8088` (HTTP: `/readyz`,
  `/metrics`, UI), without authentication; its log and data live in
  `~/.cache/ferrisrbe-local` (`FERRIS_LOCAL_DIR`).
- The worker is the `linux/arm64` binary on `debian:bookworm-slim`, the base
  of the production image, with 16 slots (`FERRIS_LOCAL_SLOTS`) and
  `/workspace` on a podman volume recreated on every run: an empty blob cache,
  like a freshly scheduled worker. In `podman machine` that volume is XFS with
  reflink, like the instance-store NVMe of the worker nodes.
  `FERRIS_LOCAL_WORKER_IMAGE` swaps the base image and
  `FERRIS_LOCAL_WORKER_LABELS` its labels (`os=linux,arch=arm64`), as
  [`conformance/`](../conformance/README.md) does.
- Each action runs under the worker image's bwrap
  (`//third_party/bubblewrap`), as in production (`FERRIS_WORKER_SANDBOX=bwrap`);
  `FERRIS_LOCAL_SANDBOX=off` runs them directly.
- The worker gives actions network unless `FERRIS_LOCAL_NETWORK=off`, the
  `FERRIS_WORKER_NETWORK` of production; a `Network` exec property (`on`/`off`)
  overrides it per action.
- The container runs without a seccomp profile or SELinux label, as an EKS
  pod does. `FERRIS_LOCAL_CGROUPS` (`auto` by default, `off`, `required`)
  is the worker's `FERRIS_WORKER_CGROUPS`: each action in a cgroup of its own,
  all of them sharing the container's memory limit minus 1 GiB.
  `FERRIS_LOCAL_MEMORY` (e.g. `3g`) sets that limit, so an action that runs
  out of memory can be told from one that takes the whole worker down.
- `--output_base` keeps the build away from your usual one, and its local
  action cache: run `bazel clean` against it between two runs you want to
  compare, or Bazel skips the actions that already succeeded.
- `--config=rbe-local` names those flags in the workspace's `.bazelrc`. It
  has to send every action to the worker, the ones a regular remote config
  keeps local (`no-remote-exec`) included, or Linux tools run on the host.

To compare a fix, build `//:worker` for `//platforms:linux_arm64` with and
without it and run the same build against each.

## UI with hot reload

With `//local:up` running, the vite dev server serves `ui/src` live on
`http://localhost:5173` and proxies `/api` (and its websocket) to the local
server; `FERRIS_API_URL` points it elsewhere:

```bash
FERRIS_OIDC_ISSUER=http://localhost:8080/realms/ferris FERRIS_OIDC_CLIENT_ID=ferris-rbe-ui bazel run //ui:dev
```

`FERRIS_OIDC_ISSUER` and `FERRIS_OIDC_CLIENT_ID` fill the same env-config the server
injects in production; the client has to accept `http://localhost:5173/` as a
redirect and a post-logout redirect URI ([docs/oidc.md](../docs/oidc.md)).

## Multi-tenancy: `tenancy/e2e.sh`

Keycloak with two tenants, the server with tenancy and auth on, and a worker,
then Bazel builds as each user; it checks what each tenant may read and
exits 1 on any failure. See [docs/tenancy.md](../docs/tenancy.md#checking-it).

## Ephemeral runners

`local/ephemeral/run.sh` builds a golden volume with a warm Bazel server and
its CRIU dump, then restores it in fresh containers over a dm-thin snapshot, a
copy and two overlays, and over three snapshots at once. It needs root podman
and a kernel with dm-thin (`podman machine` has both) and takes about five
minutes. Results and the design they
support: [ephemeral-runners.md](../docs/ephemeral-runners.md).
`local/ephemeral/watchfs_run.sh` dumps a server with and without `--watchfs`
and restores each in fresh containers that change files after the restore and,
over a fresh dump, before it: CRIU brings the inotify watches back (4,044 for
4,000 packages), a change after the restore is seen either way, and one made
while the server was dumped is seen only without `--watchfs`, which is why
`job-warm` resumes the server before the checkout. `IOPS=<n>` throttles the
disk like a gp3 volume and `PKGS=<n>` sizes the workspace.
`local/ephemeral/pids_run.sh <snapshot>` (a Linux arm64 `snapshot` binary,
`bazel build //:ferris-runner --remote_download_toplevel`) runs
`pids_e2e.sh` in that image: a server restored by `criu` alone, with the PID
floor written only afterwards, starts threads at low TIDs and its dump fails
with `Unable to create a thread: -17` in a namespace with a process on one of
them; `ferris-runner resume` writes the floor first and the dump restores anywhere.
