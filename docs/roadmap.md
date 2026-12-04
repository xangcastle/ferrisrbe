# Roadmap

What FerrisRBE does not do yet, and what would make each item worth doing.
Nothing here is scheduled: an item starts when its trigger shows up in
production data, and is validated on the [local stack](../local/README.md)
before it ships.

## Where an action's time goes

Per remote action, from `rbe_execution_phase_seconds` over two 7-day
windows: the week before the autoscaler cap went from 8 to 16 workers
(to 2026-11-01) and the week to 2026-11-10.

| Per action          | To 2026-11-01 | To 2026-11-10 |
| ------------------- | ------------: | ------------: |
| Actions in the week |        95,400 |       184,800 |
| Queued              |        11.2 s |        11.2 s |
| Input fetch         |        3.14 s |        5.36 s |
| Execution           |        1.80 s |        1.93 s |
| Output upload       |        0.11 s |        0.71 s |
| Worker hours        |          50.5 |         134.5 |

- **Moving data costs three times the execution.** In the second week
  inputs took 275 action-hours and execution 99. On the server the disk
  serves 99.5% of the reads (`rbe_cas_tier_op_seconds`), so the input fetch
  grows on the worker side; the worker's blob cache hit rate and how many
  workers start empty are not measured yet.
- **More workers did not shorten the queue.** Twice the actions took 2.7
  times the worker hours with the same wait per action: the queue is the
  pool scaling up from nothing for each burst (p90 25 s), not a pool at its
  cap.
- **Output upload** wrote the blobs of a batch one at a time, each with its
  fsync and its PUT to S3; batches are written concurrently since
  2026-11-10.

What would pay, in order:

1. **Inputs on the worker.** Measure the blob cache hit rate and the empty
   starts first; then keep workers longer in working hours, or give the
   blob cache a node-level directory that outlives the pod, as the CI nodes
   do with their warm images.
2. **Cold starts of the pool.** A floor of one or two workers in working
   hours, weighed against the worker hours, which already grew 37% per
   action.
3. **Warm images published from the main jobs.** Producers take 136 node
   hours a week and upload about 1.2 TB of image chunks; publishing from the
   jobs that already analyzed the merge, with 1 MiB chunks, removes both
   ([snapshot.md](snapshot.md)).

Reading from the other replica before S3, and deferring the upload to S3,
wait: the disk already serves almost every read, and a deferred upload
needs the replica read first, since another replica serves what this one
wrote only through S3.

## REAPI coverage

With Bazel as the only client the remaining gaps cost nothing today. Each is
in [reapi.md](reapi.md#left-out-on-purpose) with the measurement or the
reason behind leaving it out:

| Gap                                  | Trigger                                                                                                                                         |
| ------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `SplitBlob` / `SpliceBlob` (FastCDC) | Large uncompressed outputs that change a little between builds show up in the CAS; chunk the blobs a build adds against those stored, compare. |
| Partial resume of `ByteStream.Write` | Failed writes outside a full disk in `rbe_cas_*` errors.                                                                                        |
| BLAKE3 / SHA-1 digests               | Someone sets `--digest_function`.                                                                                                               |
| API versions past 2.4                | A Bazel release checks for a version above 2.1.                                                                                                 |
| `FetchDirectory`, the `Push` service | Bazel starts using them.                                                                                                                        |

## Scheduler

How it works today:

- **Queues.** Two classes: `Priority=critical` and the rest; the critical
  one is always served first. Within a class, tenants are served the least
  running first and, within a tenant, invocations by
  `(running + 1) * 2^(priority / 100)`; one invocation is first in, first
  out. Identical actions in flight merge.
- **Placement.** A worker has `FERRIS_MAX_CONCURRENT` slots (16 in production) and
  takes any action whose labels it carries, the least busy worker first. An
  action no idle worker matches goes back to the front of its queue without
  holding up the ones behind it.
- **Resources.** `CPU` and `Memory` cap an action inside its cgroup on the
  worker, but placement ignores them: every action takes one slot whatever
  it asks for. The worker registers a fixed `memory_mb: 4096` and
  `cpu_millicores: 2000`, which the server ignores.
- **Autoscaling.** `ceil((queued + running) / 16)` workers, so the pool is
  sized in slots, not in cores or memory.
- **No preemption.** A running action is never stopped for a more urgent
  one.

What actions use, measured on the `rbe:measure` run of 2026-10-30 (job
101333): 28,558 uncached remote actions of `//...` on 11 production
workers, each joined by action digest from Bazel's execution log (mnemonic)
to the `usage:` line the worker logs for it (wall time, `cpu.stat`,
`memory.peak`).

| Mnemonic          | Actions | CPU share | Wall p50 / p90 / max | Wall CV | Cores p50 / p90 | Peak memory p50 / p90 / max |
| ----------------- | ------: | --------: | -------------------- | ------: | --------------- | --------------------------- |
| ElectronBuilder   |      16 |     18.7% | 78 s / 263 s / 265 s |     0.8 | 0.97 / 1.6      | 960 MiB / 1.2 GiB / 1.3 GiB |
| KotlinCompile     |      69 |     16.3% | 25 s / 40 s / 73 s   |     0.4 | 0.51 / 1.15     | 812 / 920 MiB / 1.6 GiB     |
| GoCompilePkg      |   4,172 |     12.3% | 0.2 s / 0.5 s / 42 s |     3.1 | 0.46 / 1.14     | 54 / 113 MiB / 2.4 GiB      |
| GoStdlib          |      12 |      8.8% | 25 s / 62 s / 64 s   |     0.6 | 2.4 / 3.5       | 739 / 856 / 923 MiB         |
| CppCompile        |   4,206 |      8.7% | 0.2 s / 1 s / 6.5 s  |     1.6 | 0.33 / 0.71     | 114 / 158 / 360 MiB         |
| ViteBuild         |      46 |      7.4% | 21 s / 37 s / 124 s  |     0.9 | 0.59 / 1.05     | 825 MiB / 1.2 GiB / 6.1 GiB |
| Rustc             |     150 |      3.0% | 0.7 s / 3.6 s / 13 s |     1.2 | 0.51 / 1.67     | 281 / 493 / 712 MiB         |
| NpmPackageExtract |  12,006 |      2.0% | 30 ms / 0.1 s / 0.7 s|     0.8 | 0.77 / 0.98     | 2 / 3 / 279 MiB             |
| Javac             |      15 |      0.8% | 3 s / 15 s / 19 s    |     1.2 | 1.06 / 1.52     | 194 / 314 / 319 MiB         |

- **A few long actions take the CPU.** The 4.3% of actions that run 1 s or
  more use 80% of it; the 154 of 10 s or more (0.5%), 60%.
- **The mnemonic predicts the heavy actions.** Electron, Kotlin, GoStdlib
  and Vite are always large (CV 0.4 to 0.9). The variance is in the
  numerous cheap mnemonics, whose rare outliers (a 42 s, 2.4 GiB
  `GoCompilePkg`) cost little in total.
- **CPU is idle.** Almost every action uses one core or less; only
  GoStdlib, PioBuild and QemuEspBuild reach 2.4 to 4. The busiest workers
  averaged 1.4 to 1.9 of their 8 cores over their life.
- **Memory is what can run out.** 99% of actions peak under 512 MiB and 27
  over 1 GiB, but the peaks of the actions running at once on one worker
  added up to 14.4 GiB (an upper bound: the peaks need not coincide)
  against the 13 GiB they share. No action was OOM-killed.
- **The workers do not bound the build.** It took 1,297 s with a 451 s
  critical path.

The run covers one build: it does not show how much one action varies
between builds, and the wall time counts the process only, not fetching
inputs or uploading outputs.

Possible changes, in the order they would pay. None of them is the
bottleneck in the 2026-11-10 data (execution is a sixth of an action's time),
and the OOM kills that trigger the first are not exported yet
(`memory.events` of the actions' cgroups):

1. **Place by memory.** The server knows each action's mnemonic
   (`RequestMetadata.action_mnemonic`); a table of expected peak memory per
   mnemonic, learned from the `usage:` lines or set by hand (Vite,
   Electron, Kotlin, GoStdlib at 1 to 2 GiB, the rest one slot), would keep
   the heavy actions from piling onto one worker. The worker reports its
   real memory (the cgroup's `memory.max` minus the reserve) instead of the
   fixed `memory_mb`, and `select_worker` takes a worker only when the
   action fits. With that in place the slots per worker can grow, since the
   CPU is idle. Trigger: OOM kills in the actions' cgroups (`memory.events`),
   or a second measurement where the concurrent peaks pass the shared limit.
2. **Autoscale by memory.** Size the pool by the memory the queue is
   expected to use, not by slots, once placement does.
3. **Weigh fairness by cost.** Fairness counts running actions, so one
   invocation with ten-minute actions holds as many slots as one with
   one-second actions. Counting expected memory, or the action's past
   duration, would weigh them. Trigger: small builds waiting behind
   long-running ones in `rbe_execution_phase_seconds{phase="queued"}`.

Left out on this data: size classes (workers of several sizes
and a per-action choice learned from past durations). They pick CPU, which
sits idle here, and our variance is in sub-second actions where a wrong
choice costs little. Revisit if a second measurement shows the same action
varying widely between builds, or CPU-bound workers.

## Persistent workers

Javac, Kotlin and other compilers that Bazel runs as persistent workers
locally start a fresh JVM for every remote action. Bazel marks the tool
inputs of such actions with `--experimental_remote_mark_tool_inputs` and
sends a `persistentWorkerKey` platform property
([proposal](https://github.com/bazelbuild/proposals/blob/main/designs/2021-03-06-remote-persistent-workers.md));
a server can keep a pool of worker processes per key, for an allowlist of
mnemonics, and feed them work requests.

Today the server refuses `persistentWorkerKey` as an unknown platform
property, so that flag fails every action. Supporting it means:

- accepting the property and routing actions with the same key to workers
  that already run that tool;
- a pool of processes per key on the worker, each in its own bwrap sandbox
  and cgroup, speaking the worker protocol (JSON or proto over stdio);
- tearing a process down when its tool inputs change or it misbehaves.

Trigger: JVM mnemonics as a large share of the remote CPU, with JVM startup
a large share of each action. The first half is met: in the measurement
above `KotlinCompile` and `Javac` take 17% of the CPU, and `KotlinCompile`
runs at 0.51 cores at the median. The second is not measured yet: compare
an action's CPU time with and without a warm JVM on the local stack. Even a
large gain moves execution, a sixth of an action's time.

## Other workers

- **iOS.** A Mac mini outside the cluster as a worker for Apple builds,
  connected with a worker token.
