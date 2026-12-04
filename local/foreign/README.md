# Foreign repositories

Whether FerrisRBE warms a Bazel repository that is not Cosmos's, measured on
this machine.

```bash
# Once: Linux binaries of this checkout.
bin=~/.cache/ferris-foreign/bin; mkdir -p "$bin"
bazel build --config=linux-arm64 --remote_download_toplevel //:ferris-runner //:server
bazel build --config=linux-arm64 --remote_download_toplevel @criu//:criu  # copy the three to $bin
local/foreign/measure.sh <name> <git url> <ref> [targets]   # clone, fetch, cold analysis
RESUMES=20 local/foreign/warm.sh <name> <targets> <bazel version>
```

`measure.sh` downloads on a network that reaches the Internet and nothing
else, and analyzes with the network closed, as `warm.sh` does: `net.sh` says
how and checks it, with podman's default network as the control that does
reach the Mac. Both stop under 15 GiB free (`FERRIS_MIN_FREE_GIB`),
`measure.sh` removing what it fetched and `warm.sh` its own run. `warm.sh`
needs podman machine (root, dm-thin); the repository's code runs as an
unprivileged user in a privileged container without credentials.

On a machine of its own, as the EC2 of [`../aws-spike`](../aws-spike/spike.sh),
`FERRIS_FOREIGN_LOCAL=1` runs the containers there instead of in podman's
machine (a user with sudo, podman, dm-thin). `FERRIS_FOREIGN_MEMORY`,
`FERRIS_FOREIGN_HEAP` and `FERRIS_FOREIGN_POOL` size what they get. The network
check also wants the cloud's metadata out of reach.
[`../aws-spike/graviton.sh`](../aws-spike/graviton.sh) does the whole session:
it measures, stops if the cold analysis is under 40 s, and else resumes 20
times and compares three commits.

## What a repository needs

- **A lock file.** Without `MODULE.bazel.lock` Bazel asks the registry again
  on every new output base, and a closed network cannot answer. The harness
  adds the one Bazel wrote while fetching when the repository does not track
  it, and says so.
- **`iptables` in the job image.** CRIU runs it to lock the server's TCP
  connections; without it the dump fails.
- **A pinned Bazel.** A `.bazelversion` such as `8.x` is resolved online; the
  harness pins what it resolved to.

## Candidates, 2026-12-01

Cold `build --nobuild`, network closed, Apple Silicon podman machine (5 CPUs,
8 GiB, kernel 7.0.9, 4 KiB pages).

| Repository (targets)                           | Commit    | License    | Bazel | Cold analysis   | Data    | Verdict                          |
| ---------------------------------------------- | --------- | ---------- | ----- | --------------- | ------- | -------------------------------- |
| bazelbuild/bazel-skylib (`//...`)              | a920cdfe0 | Apache-2.0 | 8.9.0 | 3.6 to 3.8 s    | 1.8 GB  | control                          |
| bazelbuild/bazel (`//src/main/java/...`)       | 44c4567e0 | Apache-2.0 | 9.3.3 | 13.2 and 14.4 s | 5.1 GB  | under the 40 s a large one needs |
| bazelbuild/bazel (`//src/...`)                 | same      | Apache-2.0 | 9.3.3 | not measured    | 16 GB   | does not fit                     |
| grpc/grpc (`//...`)                            | 32b425a73 | Apache-2.0 | 8.7.0 | 10.5 and 11.2 s | 2.7 GB  | under 40 s; loading errors       |
| pigweed-project/pigweed (`//...`)              | 0bc811acc | Apache-2.0 | 8.9.0 | not measured    | > 23 GB | does not fit                     |
| openxla/xla (`//xla/...`, and `//xla/hlo/...`) | 509109e8e | Apache-2.0 | 8.8.2 | not measured    | > 32 GB | see below                        |
| envoyproxy/envoy                               | none      | Apache-2.0 | 9.3.2 | not measured    |         | fallback                         |

On the Graviton EC2 (c7g.4xlarge: 16 vCPUs, 30 GiB, Fedora kernel 7.3.6,
4 KiB pages), 2026-12-01, with `--nobuild`, the network closed and two passes
over an output base that already held every external repository:

| Repository (targets)                  | Commit    | Bazel | Cold analysis    | Targets | Packages | Data  |
| ------------------------------------- | --------- | ----- | ---------------- | ------- | -------- | ----- |
| openxla/xla (`//xla/...`)             | 509109e8e | 8.8.2 | 27.2 and 28.6 s  | 14,422  | 835      | 48 GB |
| bazelbuild/bazel (`//src/...`)        | 44c4567e0 | 9.3.3 | 13.8 and 14.0 s  | 3,355   | 1,247    | 16 GB |
| envoyproxy/envoy (`//source/...`)     | 4d4b90265 | 9.3.2 | 8.9 and 9.2 s    | 4,397   | 1,562    | 6.7 GB |

None reaches the 40 s that chose a large repository. The output base being
full, this leaves out extracting 40 GB of repositories, part of what an
ephemeral pod pays.

The licenses and Bazel versions are what GitHub reports and `.bazelversion`
says. openxla/xla analyzes for linux/arm64 without errors; nobody has seen it
build there.

## Results

20 of 20 restores on bazel-skylib (Bazel 8.9.0) and bazelbuild/bazel (9.3.3),
and the same actions as a fresh server over three commits after the dump.
`SCRIPT=inside_commits.sh COMMITS=3 warm.sh ...` runs that comparison (with
`DEPTH=4` in `measure.sh`).
