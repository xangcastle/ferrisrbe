# FerrisRBE: architecture, limits and ideas

November 2026. This describes FerrisRBE as it runs in production on the
cluster of Cosmos, the monorepo it grew in, and ends with what it does not do
well today and the open questions, with the data behind them. The details of each piece are
in the documents it links to; this one is the map.

## Summary

FerrisRBE is a Remote Execution API server written in Rust (57,000 lines in
`ferris-server`, `ferris-worker` and `ferris-runner`) that serves
a single client, Bazel, from an EKS cluster in one zone. It does what any REAPI
server does (CAS, Action Cache, remote execution, Remote Asset) and three
things of its own: a Build Event Service with a web UI and MCP that is
also the source of truth for what CI builds, a download proxy that shares its
cache with the CAS, and a "warm" plane that keeps already-analyzed Bazel
servers in block images and restores them with CRIU in every CI pod, so a job
starts with the analysis done.

It is built for integration rather than generality: few pieces, state that
fits in two replicas and S3, and decisions made with measurements from a real
monorepo.

## Principles behind the design

- **Bazel is the only client.** A REAPI feature is implemented when a Bazel
  flag uses it and a measurement says it pays off
  ([reapi.md](reapi.md#left-out-on-purpose)). Today that leaves out FastCDC
  chunking, other digests and `FetchDirectory`.
- **One process, two replicas, no database.** State lives on each replica's
  disk (indexes rebuilt at startup), in S3 (CAS, Action Cache, the BES journal
  and archive) and in a Kubernetes `Lease` for leadership. There is no Redis
  and no Postgres.
- **Spot and a single zone.** Workers, producers and CI runners are spot and
  live in `us-east-1f` next to the replicas; the design assumes nodes
  disappear and bytes do not cross zones.
- **Measure before building.** Every piece of the warm plane and of the
  scheduler came from a measurement (`rbe:measure`, the local stack, Bazel
  profiles), and the [roadmap](roadmap.md) lists, for each gap, the data that
  would unblock it.

## Architecture

### Topology

```mermaid
flowchart TB
  subgraph clients[Clients]
    ci["CI jobs<br/>(ephemeral pods in ci-ephemeral, spot)"]
    laptops["Laptops<br/>public gRPC endpoint + OIDC"]
    ui["Browser / MCP<br/>public UI host"]
  end
  subgraph server["rbe-cache StatefulSet, 2 replicas, infra-tools"]
    leader["Leader: Execution, workers, BES, autoscalers, producers"]
    standby["Standby: CAS, AC, Remote Asset, UI; follows the journal"]
  end
  subgraph pools[Spot pools the leader sizes]
    workers["rbe-worker Deployment<br/>c7gd.2xlarge, 0 to 16, 16 slots each"]
    producers["rbe-snapshot Jobs<br/>Graviton2, one round per profile"]
    prefetch["rbe-prefetch Jobs<br/>one per new CI node"]
  end
  s3[("S3<br/>CAS, AC, BES journal and archive")]
  kc["Keycloak"]
  prom["Prometheus / Grafana"]
  ci -- "gRPC REAPI + BES (CI token)" --> server
  laptops -- "gRPC with JWT" --> server
  ui -- "HTTP: API, UI, MCP" --> server
  server <--> s3
  leader -- "StreamWork" --> workers
  leader -- "creates and sizes" --> producers
  leader -- "creates" --> prefetch
  workers -- "CAS" --> server
  producers -- "warm-leases, image push" --> server
  server -. "JWT" .-> kc
  server -. "/metrics" .-> prom
```

Each replica opens both ports (gRPC and HTTP) before loading its indexes and
answers `/healthz` from the first second; `/readyz` waits until the disk is
indexed. Both replicas serve CAS, Action Cache, Remote Asset, the proxy and
BES reads; only the leader executes actions, holds the worker streams,
ingests build events and runs the controllers (autoscalers, producers,
prefetch, spot metrics). Leadership is a Kubernetes `Lease` that only an
already-warm replica competes for; the leader is labeled `role=leader`, which
is what the leader Service selects, and a leader that fails to renew in time
exits the process so its connections close
([`server/leader.rs`](../crates/server/src/server/leader.rs)). The data
Service (`rbe-cache-data`) prefers the replica in the client's zone.

### Data plane

```mermaid
flowchart LR
  subgraph cas[CAS]
    l1cas["Replica disk<br/>one file per blob, sharded aa/bb/…,<br/>LRU by bytes"]
    s3cas["S3 cas/sha256<br/>no expiry of its own (lifecycle)"]
    l1cas -- "write: to both before the ack<br/>read: a miss copies to disk" --> s3cas
  end
  subgraph ac[Action Cache]
    mem["In-memory L1<br/>LRU + TTL"] --> disk["Disk, protobuf per entry"] --> s3ac["S3 ac/sha256"]
  end
  subgraph bes[BES]
    jsonl["JSONL per invocation on disk<br/>+ summaries"] --> journal["Journal in S3<br/>ack only after the segment"] --> archive["Archive in S3<br/>bootstrap of an empty replica"]
  end
  subgraph proxy[Proxy and Remote Asset]
    pull["Pull-through: /proxy/host/path and FetchBlob<br/>singleflight, retention by artifact class"] -- "hardlink on promotion" --> l1cas
  end
```

- **CAS** ([`cas/backends`](../crates/storage/src/cas/backends)). The disk
  tier stores one file per blob in two levels of 256 directories, publishes
  with `rename`, verifies the SHA-256 on write and on read, and evicts by LRU
  down to the byte limit. The S3 tier stores one object per blob under
  `cas/<sha256>`; writes reach both before the ack, and a read the disk does
  not have is copied from S3 once even when many ask for it at the same time
  (`tiered.rs`). `backfill` and `refresh` upload what is missing or aging in
  S3. ByteStream and the batch RPCs accept zstd; the blob is stored
  uncompressed.
- **Action Cache** ([`cache/`](../crates/storage/src/cache)): three tiers with
  the same idea, and per tenant when multi-tenancy is on (the key is
  `sha256(tenant, digest)`). A hit is only served if every blob it references
  is still in the CAS.
- **BES** ([`bes/`](../crates/bes/src)): each Bazel stream is written to disk
  and to a journal in S3 before it is acknowledged, so the next leader loses
  nothing a client believed delivered; the standbys follow the journal. From
  the BES come the per-build summaries, the per-target and per-test indexes,
  the warm profiles, and what the UI and the MCP tools serve
  ([mcp.md](mcp.md)).
- **Download proxy and Remote Asset** ([`proxy/`](../crates/proxy/src),
  [`remote_asset_service.rs`](../crates/server/src/server/remote_asset_service.rs)):
  a single pull-through cache with two doors, HTTP for `pip`, `npm`, `apt` and
  Bazel's `--downloader_config`, and gRPC `FetchBlob` for
  `--experimental_remote_downloader`. Concurrent requests for a URL coalesce
  into one connection to the origin; the artifact is promoted to the CAS by
  hardlink, on the same PVC.
- **Multi-tenancy** ([tenancy.md](tenancy.md)): a tenant is a Keycloak group;
  Action Cache, in-flight operations, builds and fetches with credentials are
  kept apart; the CAS is shared because it is content-addressed.

### Execution plane

```mermaid
sequenceDiagram
  autonumber
  participant B as Bazel
  participant E as Execution (leader)
  participant S as Scheduler
  participant W as Worker
  participant C as CAS
  B->>E: Execute(action)
  E->>E: AC hit → immediate response
  E->>S: enqueue (class, tenant, invocation)
  Note over E,S: an identical in-flight action is joined, not repeated
  S->>W: assignment over StreamWork (least busy worker with the labels)
  W->>C: materialize input root (cached Directory, BatchReadBlobs)
  W->>W: process in bwrap + cgroup + netns, timeout
  W->>C: upload outputs (Tree, symlinks as is)
  W-->>E: result, stdout/stderr (inline up to 1 MiB)
  E->>E: ActionRecorder: AC + response, once
  E-->>B: Operation done
```

- **Scheduler** ([`execution/scheduler.rs`](../crates/execution/src/scheduler.rs),
  [roadmap](roadmap.md#scheduler)): two classes (`Priority=critical` and the
  rest), tenants served least busy first, invocations by
  `(running + 1) * 2^(priority / 100)`, FIFO within an invocation. Every
  action takes one slot whatever it is; `CPU` and `Memory` only bound the
  cgroup on the worker. No preemption. An action no connected worker can run
  fails after 600 s; one nobody is watching is cancelled after 60 s.
- **Workers** ([`worker/`](../crates/worker/src)): one process per pod that
  keeps `StreamWork` open, with 16 slots. It materializes the Merkle tree
  with per-directory and per-file concurrency, caches `Directory` messages
  and small blobs (the `node_modules` most actions share is downloaded once
  per worker, in `BatchReadBlobs` batches), runs the action under bubblewrap
  with its own network namespace and cgroup, and uploads the outputs. The
  scheduler notices a lost pod through missed heartbeats; its actions go back
  to the queue up to three times.
- **Autoscaling** ([`server/autoscale.rs`](../crates/server/src/server/autoscale.rs),
  [`nodes.rs`](../crates/server/src/server/nodes.rs)): the leader wants
  `ceil((queued + running) / 16)` workers between 0 and the maximum, scales up
  at once and down one at a time after a quiet period; it keeps the spot node
  group at `ceil(replicas / workers per node)` nodes without ever lowering
  `desiredSize` (AWS would pick the node), and cordons the one it wants to
  retire. [`spot.rs`](../crates/server/src/server/spot.rs) reads the
  cluster's terminations, launch failures and prices and exposes them as
  metrics.

### Warm plane

A Bazel server takes between 15 and 1,500 s to have Cosmos analyzed;
restored with CRIU it takes 2 s. The rest of the system exists so that this
restore is correct in a pod that has never seen those files
([snapshot.md](snapshot.md), [ephemeral-runners.md](ephemeral-runners.md)).

```mermaid
flowchart LR
  bes["BES: CI builds<br/>JOB_NAME, options, patterns"] --> profiles["Warm profiles<br/>same binary, workspace, startup<br/>and analysis-shaping options"]
  profiles --> lease["POST /api/warm-leases"]
  lease --> produce["ferris-runner produce --once<br/>pull previous image → resume → fetch<br/>→ replay ×2 → checkpoint → push"]
  produce --> cas[("CAS: sparse ext4 image<br/>64 MiB chunks, zstd,<br/>only the ones that changed")]
  cas --> prefetch["ferris-runner prefetch<br/>one image per job it serves,<br/>dumps decompressed once per node"]
  prefetch --> central[/"/var/lib/ferris-central"/]
  central --> job["ferris-runner job-warm<br/>ro loop + overlay xino=off<br/>criu restore → checkout → bazel"]
```

- **Profiles**: the BES builds with a `JOB_NAME` are grouped into those one
  server can serve: same binary, workspace, startup options and
  analysis-shaping options; reporting, connection and download options are
  ignored ([`bes/warm.rs`](../crates/bes/src/warm.rs)). Each profile carries
  what to replay (`bazel <startup> <command> <args>`).
- **Producers**: stateless Jobs on a Graviton2 pool that the leader launches
  per profile when its image falls behind `main`. A round downloads the
  previous image, mounts it read-write through a loop device, restores its
  server, fetches the commit, replays the build twice, dumps the server with
  CRIU (zstd, 2.8 to 4.4 GB), and uploads as 64 MiB chunks only what changed
  in the file (a quarter of the chunks, typically). The manifest is recorded
  in the Action Cache under `warm/<profile>/<generation>` and the lease
  announces the image.
- **Invariants** (full table in [snapshot.md](snapshot.md#why-the-restored-server-needs-an-identical-world)):
  the same `(inode, ctime)` (hence block images and overlay `xino=off`), the
  same paths, free PIDs above 2^20, the same binary and startup options, the
  same CPU features (dumps are made on Graviton2 and restore on any later
  generation, never the other way round), no live TCP, no command in flight,
  and the same runner image files the process maps.
- **Nodes and pods**: when a CI node arrives, the leader pins a prefetch Job
  to it that downloads the images of every job it serves (incremental pulls
  from the node's previous image) and decompresses their dumps once; the node
  stays tainted until then. Each job pod mounts its image read-only through a
  loop device, puts an overlay with `xino=off` on it as `~/.cache`, restores
  the server, and only then checks out the commit, so the server sees the
  changes (and, since the server watches with inotify, it sees them without
  walking the 76,000 files).
- **Ephemeral runners**: one pod per job, on spot nodes sized by the memory
  each pod requests (12 per m6g.8xlarge), scaled on the GitLab queue and
  pending pods, cordoning one node per round and preferring nodes without an
  image. The node scaler that does this is separate and not part of this
  repository.

### Observability

The BES feeds a SPA (React) with builds, targets, tests, workers, warm
profiles and metrics; an MCP server (`ferris-cli mcp` or `/mcp`) exposes the same
to agents: builds, events, summarized Bazel profiles, history per target and
test, workers, warm profiles and Prometheus queries. Every subsystem exports
`rbe_*`; this repository ships the cache dashboard
([`grafana/dashboards`](../grafana/dashboards)), and the CI dashboards
(`gitlab-ci-runners`, `ci-workload`) are kept in Cosmos, where Grafana
provisions them.

## At a glance

| Area                       | How FerrisRBE does it                                                                            |
| -------------------------- | ------------------------------------------------------------------------------------------------ |
| Language and processes     | Rust; `ferris-server`, `ferris-worker`, `ferris-runner`                                          |
| Shared state               | Per-replica disk + S3; k8s `Lease` for leadership                                                |
| CAS                        | One file per blob on disk (LRU) in front of S3 (one object per blob); zstd on the wire           |
| Action Cache               | Memory → disk → S3, per tenant                                                                   |
| Scheduler                  | Two classes, fair per tenant and invocation, fixed slots per worker, no resources, no preemption |
| Worker                     | One process, 16 slots, bwrap + cgroup + netns per action, cached `Directory` and small blobs     |
| Persistent workers         | No (rejects `persistentWorkerKey`)                                                               |
| Chunking (FastCDC)         | No, measured as not worth it here                                                                |
| Digests                    | SHA-256                                                                                          |
| High availability          | Two replicas, one leads; ~3 s failover for the cache, in-flight executions are re-adopted        |
| Authentication and tenancy | OIDC (JWT) or static tokens; tenants by group; write auditing                                    |
| BES and UI                 | Own BES with journal, UI, MCP, warm profiles                                                     |
| Dependency proxy           | Built in, same cache as Remote Asset                                                             |
| Warm clients               | Bazel servers in block images restored with CRIU in every CI pod                                 |
| Infrastructure it requires | S3 and an OIDC issuer                                                                            |

Size classes in the scheduler were ruled out with data (the workers have CPU
to spare and the variance is in sub-second actions); persistent workers wait
on measuring the JVM startup cost in Kotlin and Javac, which are 17 % of
remote CPU ([roadmap.md](roadmap.md)).

What is central here is the warm plane: besides executing actions, FerrisRBE
optimizes analysis, which in a monorepo of 11,000 packages is what a CI job
pays before its first action.

## Current limitations

With data from November 2026.

### Storage

1. **One file per blob, and metadata work on every operation.** Every read
   from the disk CAS opens the file, reads it whole, recomputes the SHA-256
   and writes the `mtime` for the LRU; every write does `fsync` and `rename`.
   With 260,000 blobs per replica it works, but it is the opposite of the
   Haystack design (SeaweedFS, which the local stack uses as its test S3),
   where a read is one `pread` at a known offset. And in S3 it is one object
   per blob: a cold build is thousands of GETs at 10 to 30 ms each.
2. **Warm images are copied byte by byte.** `image pull` rewrites the whole
   sparse file even when only a quarter of the chunks change: it reads from
   the previous one and writes to the new one, with no `FICLONERANGE` or
   `copy_file_range` (the root is ext4). A new generation is 4 to 10 GB
   written per node, plus 2.8 to 4.4 GB of decompressed dump per image.
3. **Block dedup, not file dedup.** Between two consecutive images of the same
   profile 86 % of the 64 MiB chunks change, while by file content 12.8 %
   would ([file-images.md](file-images.md)). The alternative needs a patched
   Bazel that compares digests instead of `(inode, ctime)`.

### CI nodes

4. **Disk is the bottleneck, not CPU or RAM.** With 12 pods per node
   (m6g.8xlarge, gp3 6,000 IOPS / 500 MB/s) useful CPU is 11 of 32 cores and
   8.4 cores are in iowait; the disk runs at 335 MB/s with 26 requests
   queued. Jobs spend 32 % of their time with all their tasks stalled on disk
   (PSI), and the third that lands on saturated nodes takes 75 % longer,
   almost all of it before Bazel starts. The utilization panels at 7 % are
   the empty minimum node, not usable spare capacity.
5. **Fixed cost per new node.** The runner image, a 20 to 30 GB prefetch,
   dumps, and the kubelet's `pull QPS exceeded` when 12 pods arrive at once
   with `imagePullPolicy: Always`.
6. **Work repeated per pod.** The `apple_cross_toolchain` repository is
   re-extracted in every pod after resume (35 to 100 s, into each overlay's
   upper layer), with a trigger not yet identified; the repository cache sits
   outside the image (it is now shared per node).

### Warm plane

7. **Profiles are fragile to options.** Until recently the `deploy` job was
   split into 19 profiles by a nonce and per-invocation log paths, and a
   `query` missing a Starlark semantics flag invalidated every package. Any
   new option in CI can repeat this; the list of options that do not split
   profiles is manual.
8. **CRIU sometimes fails.** Two restores out of 284 in one day (`Unable to
   create a thread: -17`), both from the deploy profile; the job goes on
   cold. And dumps are only portable to Graviton generations later than the
   producer's.
9. **Costly transitions.** A change in the profile hash leaves every job
   without an image until the new producer's first round (10 min per
   profile), and an image on a node's disk is paid in full per node.

### Execution and server

10. **Slot-based scheduler.** It places work without looking at memory or
    CPU; with 16 slots, the memory peaks of a worker's concurrent actions can
    add up to more than the shared limit (14.4 GiB against 13 GiB in the
    roadmap's measurement). Without persistent workers, every Kotlin or Javac
    action starts a JVM.
11. **One leader.** Only one replica executes, holds workers and ingests the
    BES; a failover cuts the streams. Both replicas share a zone.
12. **Replicas do not read from each other.** An L1 miss on the standby goes
    to S3 even when the other replica has the blob.
13. **Flaky tests as an infrastructure signal.** A large Rust integration
    test fails on the first attempt several times a day under load, and
    sometimes twice, breaking `main`; the system cannot yet tell an
    infrastructure failure from a code failure.

## Ideas welcome

Each item comes with the data that motivates it and how to decide it. Anyone
can take one: the [local stack](../local/README.md) reproduces the server, a
worker, the producers and S3 (SeaweedFS), and the MCP tools give the
production numbers.

| #   | Problem                                        | Possible direction                                                                                                                                   | How to decide                                                                                                                      |
| --- | ---------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------- |
| 1   | A CAS read takes one disk operation            | Append-only volumes with an in-memory index for small blobs (Haystack); in-memory LRU; verify only on write                                          | A `rbe_cas_op_seconds{backend,op}` histogram that does not exist today; compare p50 per operation in the local stack with 1M blobs |
| 2   | Thousands of S3 GETs per cold build            | 64 MiB segments as objects and blobs located by (segment, offset); `Range` to read; repacking by the existing `refresh`                              | Count GETs per build in CloudWatch; measure cold `BatchReadBlobs` time before and after                                            |
| 3   | An L1 miss on one replica goes to S3           | Disk tier → neighbor replica (the gRPC backend already exists) → S3                                                                                  | `rbe_cas_*` per tier and FetchBlob latency on the standby                                                                          |
| 4   | Image pulls copy everything                    | `FICLONERANGE` on XFS with reflink for shared chunks, with the current copy as fallback                                                              | Bytes written per pull (`rbe_warm_round_bytes_total`) and prefetch time per node                                                   |
| 5   | 4.4 GB of dump decompressed per image and node | Store the dump uncompressed inside the image: the chunks already go to the CAS in zstd and CRIU would read from the loop device                      | Image size in S3 and `unpacked … in N s` per job                                                                                   |
| 6   | Disk caps a node at 12 pods                    | Local NVMe (m6gd) with `nodeadm` RAID0, or gp3 at 16,000 IOPS; then 16 to 19 pods per node with a 6 to 7 GiB request                                 | iowait and PSI per node, pods per node, job duration by pressure tercile                                                           |
| 7   | Three spot pools with their own floors         | Merge workers and producers into the CI pool: complementary profiles (CPU versus disk)                                                               | Node-hours per pool (80 / 68 / 72 a week) and noisy neighbors in PSI                                                               |
| 8   | Block dedup                                    | Per-file images with Bazel tied to the digest ([file-images.md](file-images.md))                                                                     | Needs a decision on whether CI runs a patched Bazel; the dedup measurement is done                                                 |
| 9   | Profiles broken by new options                 | Classify options by their `OptionDocumentationCategory`/fragment instead of a manual list, or have aspect-cli declare per-invocation options as such | Profiles per job in `rbe_warm_profiles` after every CI change                                                                      |
| 10  | Failing CRIU restores                          | Reproduce `-17` (EEXIST when creating a thread) in the local stack with the real dump; `--tcp-close` and reserved PIDs were already checked          | `ferris_job_warmups_total{result}` per profile                                                                                     |
| 11  | Scheduler without resources                    | A table of expected memory per mnemonic (learned from the `usage:` lines) and placement by memory; then more slots per worker                        | OOMs in the cgroups' `memory.events`; `rbe_execution_phase_seconds{phase="queued"}`                                                |
| 12  | A JVM per action in Kotlin and Javac           | Persistent workers by `persistentWorkerKey` (design in the [roadmap](roadmap.md#persistent-workers))                                                 | Action CPU with and without a warm JVM in the local stack                                                                          |
| 13  | A single leader                                | Execution on both replicas with a shared worker registry, or at least BES ingestion on both                                                          | Failover cuts in `rbe_*` and in CI traces                                                                                          |
| 14  | Infrastructure failures that break `main`      | Classify in the BES a `TestResult` that passes on retry and correlate it with node pressure; automatic retry in the runner on that signal            | Per-test history (`rbe_test_history`) crossed with node PSI                                                                        |
| 15  | Pod startup per job                            | Persistent pods per job type that resume a server per job, or runners that recycle the pod with `exec` instead of a new one                          | The 19 s of startup and 10 s of cleanup per job in the traces                                                                      |

What does not count as an idea: generalizing for other clients. FerrisRBE
will only support Bazel, and every REAPI capability Bazel does not use stays
out until it does.

## How to measure

- Bazel profile of a build: `GET /api/builds/<id>/events` gives the digest of
  `command.profile.gz`; `POST /api/cas/urls` returns a signed S3 URL; in the
  JSON, `fsvc.getDirtyKeys`, `compute main repo mapping` and
  `Fetching repository` explain startup, and `rbe_build_profile` summarizes
  the actions.
- Nodes: `node_pressure_io_*` (PSI), `node_disk_io_time_*`, `kube_pod_info`
  per node, in Prometheus through `rbe_prometheus`.
- Warm plane: `rbe_warm_profiles`, `rbe_warm_*` and the job traces
  (`pulled image`, `resumed the Bazel server`, `Analyzed N targets (M packages
  loaded`).
- Everything else: [`local/README.md`](../local/README.md) to reproduce before
  proposing.
