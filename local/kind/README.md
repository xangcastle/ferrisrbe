# FerrisRBE in kind

Two `rbe-cache` replicas with leader election, one worker and SeaweedFS as
S3, built from this checkout. It reproduces what the [local stack](../README.md)
cannot: a leader change, a replica dying while a build runs, the BES journal
and the data plane spread over replicas. Run the scenario that matches a
change before opening a merge request that touches them.

Requires `kind`, `kubectl` and `podman` on `PATH` (`bazel run //:bazel_env`
from the repository root provides them) and a `podman machine` with about
8 GiB.

```bash
cd local/kind
./up.sh                  # build the images, create the cluster
./scenario.sh rollout    # one scenario, see below
./reload.sh              # after a code change: rebuild and roll out
./down.sh                # delete the cluster and the scenarios' state
```

The cluster is `ferris` and its state (kubeconfig, output bases, logs) lives
in `~/.cache/ferrisrbe-kind` (`FERRIS_KIND_DIR`). `kubectl -n ferris` works
with `KUBECONFIG=~/.cache/ferrisrbe-kind/kubeconfig`.

| Port  | Reaches                                   |
| ----- | ----------------------------------------- |
| 30094 | the leader (`rbe-cache` Service, gRPC)    |
| 30080 | the leader (HTTP: UI, `/api`, `/metrics`) |
| 30095 | `rbe-cache-0` only                        |
| 30096 | `rbe-cache-1` only                        |

The worker reads and writes the CAS through `rbe-cache-data`, every Ready
replica, as in production.

## Leader changes: `scenario.sh`

`./scenario.sh <event>` runs 48 remote actions of 3 s each, with BES, against
the leader, and triggers the event `AT` seconds in (default 12). It reports
the exit code, whether every output is from this run (`own`) or another
(`FOREIGN`, which must never happen), and the invocation's status on both
replicas.

| Event         | What it does                                                                                                   | Expected                                                                                   |
| ------------- | -------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------ |
| `none`        | nothing                                                                                                        | rc=0 in ~37 s, 48 own, `success` on both replicas                                          |
| `rollout`     | `rollout restart` of the StatefulSet                                                                           | rc=0, no action re-executed, workers without a leader for ~0.5 s                           |
| `delete`      | deletes the leader's pod                                                                                       | as `rollout`                                                                               |
| `crash`       | `kill -9` of the leader's process                                                                              | rc=0 in ~50 s; the actions in flight keep running and the next leader adopts them          |
| `hang`        | `SIGSTOP` of the leader for `HANG` s (15)                                                                      | rc=0 in ~55 s; the leader exits when it resumes                                            |
| `warm`        | 1.2 GiB into the standby's volume                                                                              | the leader hands over within ~30 s; rc=0                                                   |
| `cut`         | `kill -9` of the Bazel server                                                                                  | the build is `in_progress` until ~120 s after the cut, then `interrupted` on both replicas |
| `rollout-cut` | `rollout restart`, then `kill -9` of the Bazel server once both replicas are Ready                             | as `cut`                                                                                   |
| `crash-cut`   | `kill -9` of the leader and of the Bazel server at once: the next leader knows the build only from the journal | `interrupted` on both replicas within ~200 s                                               |

`EXTRA_FLAGS` go to the build, e.g.
`EXTRA_FLAGS=--bes_upload_mode=nowait_for_upload_complete`, the mode CI uses.

`warm` needs volumes whose usage differs per replica: in kind the PVCs share
the node's disk, so start the cluster with `FERRIS_KIND_TMPFS=1 ./up.sh`
(a tmpfs per replica and `FERRIS_LEADER_HANDOVER_MIN_GB=1`).

## Executions across a leader change: `queue.sh`

The queue lives in the leader's memory, but workers keep running what they
hold across a leader change and the next leader adopts it, so Bazel's
resubmissions join the running executions instead of starting them again.
`./queue.sh <event>` (`none`, `rollout`, `delete`, `crash`) runs `N` actions
of `D` seconds (8 and 60: more than the 4 slots of the worker take at once)
and triggers the event `AT` seconds in (50). It counts how many times the
actions started: more than `N` means some ran again. `LATE=1` starts a build
of 4 actions of 5 s 12 s after the event, to measure how long a build
arriving during the handover waits; with `none` it is the control.

| Event                      | Main build | Ran again | `LATE` build |
| -------------------------- | ---------- | --------- | ------------ |
| `none`                     | ~126 s     | 0         | ~64 s        |
| `rollout`                  | ~126 s     | 0         | ~64 s        |
| `delete`                   | ~126 s     | 0         | ~64 s        |
| `crash`                    | ~135 s     | 0         | ~8 s         |
| `rollout`, before adoption | 181-190 s  | 4-8       | ~7 s         |

The `LATE` build waits for the running actions to free a slot, as without
an event; before adoption it started at once only because the handover
killed them.

## Data plane: `data.sh`

CAS, ByteStream and ActionCache write through to S3 and read through to it,
so either replica serves what the other wrote. These scenarios check it with
40 actions that each read the same 2000 files. Give SeaweedFS an S3-like
latency first: `./netem.sh 20` (milliseconds; `./netem.sh off`).

| Scenario   | What it does                                                                                                                       | Expected (20 ms)                                                                                                            |
| ---------- | ---------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| `compare`  | executes on the leader with the cache on the leader, then on the standby; then cache-only builds of each against the other replica | 40/40 everywhere; the standby 10-17 % slower; cache-only builds all `remote cache hit`                                      |
| `spread`   | 8 cache-only builds through a Service over both replicas                                                                           | each build entirely on one replica, chosen per connection                                                                   |
| `failover` | 3 builds through that Service, deleting the replica serving the cache 8 s in                                                       | rc=0 and 40/40; ~0 s lost when it is the standby, ~3 s when it is also the leader                                           |
| `asset`    | `http_file` fetched through one replica's downloader and read through the other's cache, both ways                                 | rc=0 both ways            ; before it, `Missing digest` both ways, because Remote Asset left the blob on one replica's disk |
| `upload`   | local execution uploading its results to `rbe-cache-0`, then a cache-only rebuild against `rbe-cache-1`                            | 40 local, then 40 `remote cache hit`; no update rejected                                                                    |

## Limits

- One node: no node or zone failure, no zonal volumes.
- SeaweedFS answers in microseconds; `netem` adds latency but not S3's
  throughput or its tail.
- The Kubernetes API is kind's: an API outage is not reproduced.

## BES size cap: `bes-cap.sh`

`./bes-cap.sh` sets `FERRIS_BES_MAX_SIZE_GB` (`CAP_GB`, 0.0015) with a
retention pass every 5 s (checked every 30 s) and the archive synced every
10 s, then runs four streams of 6 small builds with BES against the leader.
It passes when every build succeeds, both replicas end under the cap with a
`.retention-floor`, neither imports a build from the archive in the 40 s
that follow, and the standby, given an empty volume, bootstraps from the
archive and comes back under the cap.

| Run        | Builds | Under the cap            | Imports after | Empty standby               |
| ---------- | ------ | ------------------------ | ------------- | --------------------------- |
| 2026-10-23 | 24/24  | 1272 and 1264 of 1464 KB | 0 and 0       | 122 builds fetched, 1348 KB |

The empty standby fetches every archived build: kind sets no
`FERRIS_BES_MAX_RETENTION_DAYS`, which bounds the bootstrap, and the floor is
on the lost volume. The size cap trims it at its first pass.

## Worker autoscaler: `autoscale.sh`

`./autoscale.sh` turns on the leader's autoscaler (`FERRIS_AUTOSCALE_*` on the
StatefulSet, `deployments/scale` on the Role) with 4 slots per worker, at most
3 workers and `SCALE_DOWN` seconds (15) before scaling down. From zero workers
it builds 9 actions of 10 s and 3 of 60 s, and passes when the build succeeds,
3 workers came up, no worker was lost while the idle ones drained under the
long actions, and the Deployment ends at zero.

| Run        | Build | Peak workers | Workers lost | Back to zero |
| ---------- | ----- | ------------ | ------------ | ------------ |
| 2026-10-23 | 63 s  | 3            | 0            | 65 s         |

kind has no node group, so the node half of the autoscaler
(`FERRIS_AUTOSCALE_NODEGROUP`, `crates/server/src/server/nodes.rs`) is covered only by unit
tests against a fake pool; its EKS and Auto Scaling calls were checked
read-only against the real APIs.

## Per-action sandbox: `sandbox.sh`

`./sandbox.sh` runs the same probe actions twice against the worker, first
with `FERRIS_WORKER_SANDBOX=off` as a control and then with `bwrap`. The probes
check:

- TCP to `rbe-cache:9094`, with and without `Network=on`;
- whether the service account token is there;
- what `/workspace` holds;
- whether the worker's `environ` is readable through `/proc/1`;
- `CapEff`;
- one action reading another's `environ`, `cwd` and `root` through `/proc`
  while the other runs.

Every probe that reads the pod runs with `Network=on`, the case that gets no
namespace at all without the sandbox. The script passes when the control
shows every leak and the sandbox closes all of them.

| Probe                         | `off`                   | `bwrap`            |
| ----------------------------- | ----------------------- | ------------------ |
| TCP without / with Network=on | blocked / reached       | blocked / reached  |
| service account token         | visible                 | hidden             |
| entries in `/workspace`       | 13 (cache, other execs) | 1 (its own)        |
| worker `environ`              | readable                | denied             |
| `CapEff`                      | `00000000a80425fb`      | `0000000000000000` |
| another action's process      | environ, cwd, root read | none               |

Run on 2026-10-23.

The worker's `/proc` is bound read-only. A fresh procfs is refused inside a
pod whose runtime masks `/proc` (`Can't mount proc on /newroot/proc:
Operation not permitted`), so the PID namespace is shared too. The isolation
of other processes comes from the user namespace: each action has its own, and
holds no capabilities over the others.
