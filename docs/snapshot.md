# Snapshots

`//:ferris-runner` gives CI jobs a warm Bazel server: one that already holds
the analysis of the job's targets, so the first command loads no package. It was
called `snapshot`, a name neither the images nor the targets keep. A Bazel
server takes between 15 and 1,500 s to reach a warm analysis of a large
monorepo; restored with CRIU it takes about 2 s.

The binary has three layers, each built on the one below:

| Layer        | Commands                                                        | What it does                                                                 |
| ------------ | --------------------------------------------------------------- | ---------------------------------------------------------------------------- |
| Bazel server | `checkpoint`, `resume`, `unpack`, `reserve-pids`                | dump a running server with CRIU and bring it back over the same files        |
| Storage      | `volume setup\|freeze\|drop\|trim\|destroy`, `image push\|pull` | keep those files on dm-thin volumes and in the FerrisRBE CAS as block images |
| CI           | `produce`, `produce --once`, `prefetch`, `job-warm`             | the producers that keep servers warm and the job pods' warm-up               |

The design, the measurements behind it and its history are in
[ephemeral-runners.md](ephemeral-runners.md); this page documents what the
binary does and how to operate it.

```mermaid
flowchart LR
  subgraph rbe[FerrisRBE]
    bes[BES: CI builds] --> profiles[warm profiles]
    profiles --> leases["POST /api/warm-leases"]
    cas[(CAS + S3: block images)]
    images["GET /api/warm-images"]
  end
  subgraph central["rbe-snapshot Jobs the leader launches, Graviton2"]
    produce["ferris-runner produce --once"]
  end
  subgraph node["CI node"]
    prefetch["rbe-prefetch Job the leader pins to the node<br/>ferris-runner prefetch JOB..."]
    centraldir[/"/var/lib/ferris-central"/]
    job["job pod<br/>ferris-runner job-warm TYPE"]
  end
  leases -- profile --> produce
  produce -- "image push warm/PROFILE/GEN" --> cas
  produce -- "published image" --> leases
  images -- "image of each job" --> prefetch
  cas -- "image pull, from the node's previous image" --> prefetch --> centraldir
  centraldir -- "mounted read-only" --> job
```

## Why the restored server needs an identical world

CRIU restores memory exactly as it was dumped. Everything the Bazel server
holds in that memory about the outside world has to still be true, or the
restore is wasted (the client restarts the server, or Skyframe reloads every
package) or unsafe (the process crashes or computes wrong results).

| #   | Invariant                                              | Without it                                                                                                                    | Enforced by                                                                                                                                                                                              |
| --- | ------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1   | Same files with the same (inode, ctime)                | Bazel identifies every watched file that way: a copy, even unchanged, reloads the 11k packages                                | block-level copies (dm-thin snapshots, `e2image`) and overlays with `xino=off`                                                                                                                           |
| 2   | Same absolute paths                                    | workspace, `output_user_root`, install base and repo contents cache are baked into the server                                 | fixed paths under `/home/podman/.cache`; jobs work in the generation's checkout (`GIT_STRATEGY: none`)                                                                                                   |
| 3   | Same PIDs and TIDs, free in the new pod                | CRIU gives them back as they were and fails when they are taken                                                               | `reserve-pids` writes `kernel/ns_last_pid` so servers are born above 2^20; `checkpoint` refuses a server or a thread below it                                                                            |
| 4   | `server/server.starttime` matches the restored process | the client guards against reused PIDs by comparing the bytes, and kills the server                                            | `resume` rewrites it with field 22 of `/proc/<pid>/stat`, no trailing newline                                                                                                                            |
| 5   | JVM started with `-XX:-UsePerfData`                    | the JVM maps `/tmp/hsperfdata_*`, which the new pod lacks                                                                     | `checkpoint` refuses a server without it                                                                                                                                                                 |
| 6   | Every CPU feature of the dump, same SVE vector length  | CRIU checks nothing on aarch64: JIT or SVE code dies with SIGILL or computes wrong results                                    | `cpu.rs` records HWCAP, HWCAP2 and the vector length; `resume` refuses a CPU that lacks any of them                                                                                                      |
| 7   | No live TCP connection                                 | the pod's IP changes                                                                                                          | `criu restore --tcp-close`; Bazel reopens its gRPC channels                                                                                                                                              |
| 8   | No Bazel command in flight during the dump             | a server dumped mid-command comes back inconsistent                                                                           | `checkpoint` takes the client's OFD lock on `<output_base>/lock`                                                                                                                                         |
| 9   | Same Bazel binary and startup options                  | the client restarts the server ("startup options are different")                                                              | producers replay the jobs' exact command lines with `--ignore_all_rc_files`                                                                                                                              |
| 10  | Same contents of the runner image files it maps        | CRIU maps the loader, libc and locale files back by path and compares only sizes                                              | `host_files.rs` records size and SHA-256 of every file mapped from outside the output user root; `resume` refuses any change                                                                             |
| 11  | None of the producer's environment in the server       | the server keeps the environment of the client that started it, and its dump reaches every job: the producer's tokens with it | replays run with `PATH`, `LANG`, `LC_*`, `TMPDIR`, `TZ` and `FERRIS_REPLAY_ENV`'s names alone; the producer warms cold a resumed server that carries other variables of its own, and refuses to dump one |

A dump is the server's memory, so it holds what the server held:
Bazel's credential cache keeps the last answer of the credential helper
for `--credential_helper_cache_duration`, and that answer is the
producer's FerrisRBE token. Give the producers the same token the jobs get,
so a job that reads it from its restored server learns nothing it lacked.

Dumping and restoring needs root, or `CAP_CHECKPOINT_RESTORE` plus
`CAP_SYS_ADMIN` (for `map_files` and `ns_last_pid`). Sources that changed
after the dump are still picked up: Bazel checks every file it watches on the
next command, and only the changed packages reload.

## The Bazel server

```mermaid
sequenceDiagram
  autonumber
  participant P as producer
  participant B as Bazel server
  participant C as CRIU
  participant J as job pod
  P->>P: reserve-pids (ns_last_pid = 2^20)
  P->>B: bazel ... (server born above 2^20)
  P->>B: OFD lock on OUTPUT_BASE/lock
  P->>C: criu dump --leave-running --tcp-established --file-locks
  C-->>P: server/criu/*.zst (zstd level 3)
  Note over P,J: volume frozen, snapshotted, published
  J->>J: reserve-pids (the thawed JVM's new threads land above 2^20)
  J->>C: criu restore --tcp-close --restore-detached
  C-->>J: same PIDs, same memory
  J->>J: rewrite server/server.starttime
  J->>B: bazel ... (0 packages loaded)
```

`checkpoint <OUTPUT_USER_ROOT>` dumps every Bazel server running under it
into its output base (`server/criu`) with
`criu dump --tcp-established --link-remap --file-locks --ext-unix-sk`:

- It takes the output base lock the way the client does for every command
  (an OFD write lock on the first byte of `<output_base>/lock`) and holds it
  during the dump. A server still busy after 15 s is not dumped, and
  `checkpoint` then fails once it has dumped the others, so a producer
  publishes nothing that round.
- A process counts as the server only when its start time matches
  `server/server.starttime`, so a reused PID is never dumped.
- It refuses a server below the PID floor, one with any thread below it
  (born before the floor was written, so it would collide with a later pod's
  processes) or one started without `-XX:-UsePerfData`, and writes the CPU's
  `HWCAP`, `HWCAP2` and SVE vector length to `server/criu/cpu`.

`resume <OUTPUT_USER_ROOT>` brings back every dumped server with
`criu restore --tcp-close --restore-detached`, rewrites
`server/server.starttime`, and removes the dump whether or not the server came
back: a dump is good for one resume only, so a server never comes back over an
output base another server has written since. It reserves the PIDs right
before each restore (CRIU asks for the dumped IDs explicitly, so the floor
does not get in its way) and once more at the end, when there is no dump.

| Flag              | Effect                                                                                                                                                         |
| ----------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--scratch <DIR>` | CRIU works on uncompressed images in DIR (best memory-backed) and the output base keeps them as `server/criu/*.zst`: a 4.3 GB dump takes 0.84 GB               |
| `--leave-running` | (`checkpoint`) dump without stopping the servers; producers keep theirs warm                                                                                   |
| `--images <DIR>`  | restore from the images `unpack` left in DIR, which may be read-only; CRIU works in the scratch directory, or next to the dump without `--scratch` (`criu -W`) |
| `--only <BASE>`   | resume that output base's server alone, so a job pod holds one server in memory instead of every server of the generation                                      |
| `--background`    | lock every output base with a dump and return; a forked child restores them, so a command waits only for its own server                                        |

`unpack <OUTPUT_USER_ROOT> <IMAGES_DIR>` decompresses the dumps once into
`<IMAGES_DIR>/<output base>`, so every job pod on a node resumes from the same
read-only images instead of decompressing its own. `checkpoint` and
`resume --background` also serve any runner whose volume outlasts its pods:
`resume` on start, `checkpoint` on stop, nothing to pack.

### The PID floor

```mermaid
flowchart LR
  low["low PIDs<br/>init, runner, git, the job"] --- gap["free"] --- floor["from 2^20 = 1,048,576<br/>Bazel server and its JVM threads"] --- max["kernel.pid_max<br/>4,194,304"]
```

The JVM has hundreds of threads with consecutive IDs and CRIU needs every one
of them free. A new pod's processes take low PIDs, so a server born above
2^20 never collides with them. This needs `kernel.pid_max` above 2^21 (the
64-bit default is 4,194,304) and `CAP_SYS_ADMIN` to write `ns_last_pid`.

The floor has to be in place whenever the server may start a thread, not
only at its birth: a JVM thawed by `criu restore` starts threads at once
(JIT compiler, GC, idle tasks), and those take the namespace's next PIDs.
A producer restores its previous generation right after pulling it, with
hundreds of PIDs used by the pull, so a thread born before the floor was
written got a TID in the hundreds, travelled in every later dump, and failed
the restore (`Unable to create a thread: -17`, EEXIST) in exactly the pods
that had pulled the image themselves and so had `sudo`, `snapshot` or `criu`
sitting on that ID. `resume` therefore reserves the PIDs before the restore.

### The CPU check

`resume` requires every HWCAP and HWCAP2 bit of the dump's CPU, and the same
SVE vector length. A dump made on Graviton2 (no SVE) therefore runs on
Graviton3 and 4; one made on Graviton3 or 4 runs only on the same family,
because their vector lengths differ. That is why the central producers run on
the Graviton2 node group `rbe-snapshot-arm64-g2-1f`. When the check fails, `resume`
refuses and the job starts cold.

### The runner image check

A server maps files of the runner image it ran in, from outside its volume:
in the VM, 24 of them (~8 MB), the dynamic loader, libc, libstdc++, zlib, NSS
modules, `gconv-modules.cache` and the `C.utf8` locale. The JDK and Bazel's
JNI libraries live in the install base, on the volume. `checkpoint` records
each file's size and SHA-256 in `server/criu/host-files`; `resume` refuses a
dump when one is missing or differs, so the job starts cold until the
producers dump under the new image. Without the check CRIU refuses only files
of another size (`LC_NAME has bad size 100 (expect 62)`), and maps one of the
same size with other contents under code that expects the old one. Files
JNI unpacks under `/tmp` and unlinks are not recorded: CRIU keeps them in the
dump as ghost files.

### Measured restore

Cosmos on an ext4 image holding the output base, the repo contents cache and
the checkout, cloned block by block and mounted in a new container:

| Step                                                  | Time   |
| ----------------------------------------------------- | ------ |
| `criu restore`, page cache cold (4.4 GB dump)         | 35 s   |
| First analysis, page cache cold                       | 16.5 s |
| Metadata read ahead (`find` over 433k inodes)         | 9.0 s  |
| First analysis after the read ahead                   | 1.5 s  |
| After a change to one `BUILD` file (1 package loaded) | 1.1 s  |

No package is reloaded; what is left is reading from the volume. The
tar-based `save`/`restore` this replaced took 549 s to unpack 25 GB, then 11 s
of analysis reloading all 10,775 packages.

## Thin volumes

A producer keeps its warm cache on a dm-thin volume over two loop files, and
publishes read-only snapshots of it. `ferris-runner volume` drives the kernel's
device-mapper, loop, mount and `FITRIM` ioctls directly, so the container
needs no LVM, udev, `dmsetup` or `losetup`; only `mkfs.ext4` stays external.

```mermaid
flowchart TB
  subgraph files["FERRIS_DIR/pool"]
    data[data.img] --> loopd[loop]
    meta[meta.img] --> loopm[loop]
  end
  loopd --> pool[("ferris-pool: dm-thin pool")]
  loopm --> pool
  pool --> work["ferris-work, thin 0<br/>mounted rw at /home/podman/.cache"]
  pool --> snap["snapshot, thin N<br/>same blocks, same inodes and ctimes"]
  snap --> pushed["central: activated as ferris-snap,<br/>image push, then dropped"]
  snap --> gen["node: mounted ro at gen/ID"]
```

```bash
ferris-runner volume setup --dir /var/lib/ferris/producer-0 --pool ferris-pool-0 \
  --volume ferris-work-0 --size 70G --owner 1000:1000 /home/podman/.cache
read -r thin device < <(ferris-runner volume freeze --dir /var/lib/ferris/producer-0 \
  --pool ferris-pool-0 --volume ferris-work-0 --as ferris-snap-0)
ferris-runner image push --name warm/<profile>/<generation> "$device"
ferris-runner volume drop --dir /var/lib/ferris/producer-0 --pool ferris-pool-0 \
  --device ferris-snap-0 "$thin"
ferris-runner volume trim /home/podman/.cache
```

| Command   | Behaviour                                                                                                   |
| --------- | ----------------------------------------------------------------------------------------------------------- |
| `setup`   | idempotent: reuses the loop devices, pool and mount it finds; formats and mounts the volume the first time  |
| `freeze`  | suspends the volume (flushing its file system), takes the snapshot and resumes it on every path, errors too |
| `drop`    | refuses a snapshot whose device is still open                                                               |
| `trim`    | hands the blocks no file uses back to the pool                                                              |
| `destroy` | unmounts, removes the devices and the pool, deletes its files                                               |

The pool keeps its files at `pool/data.img`, `meta.img`, `size`, `thin-0` and
`next-thin`. A privileged container gets a copy of `/dev` when it starts, so
`snapshot` creates the nodes of the devices it adds from the numbers the
kernel returns. A deleted thin volume frees its blocks inside `data.img` but
never shrinks the file.

## Block images in the CAS

`image push` keeps a volume in FerrisRBE itself, without a bucket of its own.
`e2image -ra` copies the used blocks into a sparse file, cut into 64 MiB
chunks at fixed offsets; each chunk holding data is compressed and stored in
the CAS unless it is already there. A block nobody wrote since the last
generation lands in the same chunk with the same bytes, so a generation
uploads only what changed. The manifest is recorded in the Action Cache under
the image name, which keeps it within the caller's tenant.

With `FERRIS_API_URL` (a producer always has it) "already there" means on S3,
where jobs read the chunks: `POST /api/cas/urls` asks S3, not the server's
disk, and `PUT /api/cas/blobs/{hash}/{size}` stores a chunk on S3 only, after
the server checks its bytes against the digest. Before recording the
manifest the push asks S3 again for every chunk it names, inherited ones
too, and uploads whatever the bucket's lifecycle expired, packed from the
image (an inherited chunk's blocks are still there): an image is recorded
only once S3 holds all of it. Without an API, or against a server without
the upload endpoint, chunks go through the CAS as before.

```mermaid
flowchart LR
  dev[snapshot device] -- "e2image -ra" --> sparse[sparse ext4 image]
  sparse --> c0[chunk 0] & c1[chunk 1] & cn[chunk N]
  c0 & c1 & cn -- "zstd, skip zeros,<br/>skip if on S3" --> cas[(CAS on S3)]
  cas --> manifest["manifest.json in the Action Cache,<br/>keyed by the image name"]
```

`--alias <NAME>` records the same manifest under a second name too. A central
producer pushes every generation with `--alias warm/<profile>/latest`, so the
newest image of a profile can be pulled by that name without asking the
leader, which keeps published images only in memory.

`image push` stages the sparse file in `--scratch <DIR>` (the temporary
directory by default). `image pull --name <name> <file>` rebuilds the sparse
file, fetching `--jobs <N>` chunks at once (16), verifying every
chunk against its digest and leaving zero runs as holes, and prints the
metadata given to `push --meta`. With `FERRIS_API_URL` it reads the chunks
straight from S3 through URLs the server signs (`POST /api/cas/urls`), so many
nodes pulling at once do not share the server's bandwidth with the builds; a
chunk without a URL, or whose URL fails, comes over ByteStream. S3 has 5 s to
answer a connection and 30 s between two reads; once it does not, the rest of
the pull leaves it and reads every chunk from the server, so a node with no way
to the bucket waits once: 34 s against 98 for one image in kind, and 22 with S3.

Two central images of cosmos published on 2026-10-29:

| Profile | Chunks | Compressed | New since the last image | Push  |
| ------- | ------ | ---------- | ------------------------ | ----- |
| lint    | 157    | 2,531 MB   | 41 chunks, 792 MB        | 58 s  |
| test    | 325    | 5,846 MB   | 93 chunks, 1,369 MB      | 145 s |

## Central producers: `ferris-runner produce`

In cosmos the central images come from the leader's producer Jobs and
`ferris-runner produce --once` ([Stateless rounds](#stateless-rounds-ferris-runner-produce---once));
the long-running producer below is what each round repeats once, and what
the StatefulSet `ferris-producer` ran until the Jobs replaced it.

The long-running producer keeps warm the profiles FerrisRBE learns
from the CI builds of the last day (`GET /api/warm-profiles`, MCP tool
`rbe_warm_profiles`): groups of jobs that one server can serve. Each pod
leases one profile and publishes an image of it on every new commit of the
default branch.

```mermaid
stateDiagram-v2
  [*] --> Lease
  Lease --> Idle: no profile leased
  Lease --> Reset: profile changed
  Reset --> Warm: thin volume recreated empty
  Lease --> Idle: HEAD already published
  Lease --> Warm: new commit
  Warm --> Publish: BEP shows a configured target
  Warm --> Idle: no analysis after two replays
  Publish --> Announce: image pushed
  Announce --> Idle: lease call names the image
  Idle --> Lease: after FERRIS_INTERVAL
```

- **Lease.** `POST /api/warm-leases` with the profile it holds, the
  repositories it may clone (`FERRIS_ORIGINS`) and its cache directory. A
  producer keeps its profile while it ranks within as many places as there are
  live producers, so a reordering does not throw away a warm volume. Leases
  last 15 minutes.
- **Warm.** Fetch the default branch and replay the profile twice as the job
  user. The command line is the one the job's client ran, rc files already
  expanded:
  `bazel --ignore_all_rc_files <startup options> <command> <reporting flags> <options> -- <patterns>`.
  Reading the rc files again would repeat options, and the job's client would
  kill the server. The replay is warm once its Build Event Protocol file shows
  a configured target. When the fetch changed a file under a `.bazelignore`
  directory, which the restored server's watcher does not cover, the first
  replay passes `--nowatchfs` and stats every file; the second one, with
  `--watchfs` again, re-creates the watcher the dump carries. The replay also
  passes `--experimental_remote_cache_ttl` as the jobs' rc files set it
  (`REPLAYED_OPTIONS` in `bes/warm.rs`): the dumped server stamps each remote
  output with that lease, and with Bazel's default of 3 h every job that
  resumed an older generation asked the action cache about every action
  again. It passes `--output_groups` too: the groups pick the actions a build
  runs, and a lint replay without them analyzed the aspects but never ran
  their actions, so every lint job ran all of them again. And `--lockfile_mode`: a
  server dumped under the default mode and resumed under the jobs' `error`
  re-resolved bzlmod on every command (449 registry files, 3 s per job).
- **Publish.** Wait `FERRIS_IDLE_GC_SECONDS`, `checkpoint --leave-running`,
  `sync`, freeze the volume, `image push --name warm/<profile>/<generation>`
  with the commit and the paths as metadata, drop the snapshot and trim.
- **Announce.** A lease call right after the push sends the image in
  `published`, and `GET /api/warm-images` starts serving it; if that call
  fails, the next renewal sends it.

Its state is one `state.json` in `/var/lib/ferris/producer-<ordinal>`, written
whole after each step that took effect, so a producer killed anywhere resumes
from the last complete one. A snapshot device left by a killed producer is
removed before the first round. As the container's PID 1, it reaps the
orphans daemonized Bazel servers leave.

## Stateless rounds: `ferris-runner produce --once`

One round of a producer that keeps nothing between rounds, for pods that go
away after it (the `rbe-snapshot` pool FerrisRBE sizes). It takes the same
environment as `produce`.

1. Lease a profile.
2. Read only the manifest of the image the leader named in the lease, the
   newest it serves for the profile, or of `warm/<profile>/latest` when it
   named none. When it was warmed at the repository's `HEAD`, announce that
   image and stop: nothing is pulled or pushed.
3. Pull that image into `FERRIS_DIR/producer-<ordinal>/volume.img` and mount
   it read-write over a loop device at the cache directory; without an image,
   an empty sparse file of `FERRIS_POOL_SIZE` is formatted instead.
4. Resume the servers dumped in it. One that does not come back (another CPU
   family, another runner image) is warmed again over the files the image
   holds.
5. Fetch, replay twice and check the analysis, as `produce` does.
6. Dump the servers, stopping them, trim, unmount and push the file as
   `warm/<profile>/<generation>` with `--alias warm/<profile>/latest`. The
   file keeps the block layout of the image it started from, so only the
   chunks this round wrote are uploaded. Then announce it.

No dm-thin pool is needed: the image file is the volume.

With `FERRIS_PROFILE` set, the lease asks for that profile (`want`) and gets
it whenever it is eligible and nobody holds it. That is how the leader's
producer jobs (`FERRIS_SNAPSHOT_JOB_TEMPLATE`, `crates/server/src/server/snapshot.rs`) run:
every `FERRIS_SNAPSHOT_INTERVAL_SECS` the leader finds the profiles whose newest
image is behind the head of `FERRIS_SNAPSHOT_BRANCH`, as the newest build of
that branch in the BES names it, and launches a Job from the template for
each one that has none running, up to `FERRIS_SNAPSHOT_MAX_JOBS`. An image
younger than `FERRIS_SNAPSHOT_MIN_AGE_SECS` does not count as behind: when
commits land faster than that, each profile gets one round per interval
instead of one per commit (nine profiles took ~30 min of producer time and
a full prefetch on every CI node per commit, 2026-11-08).

Each image names in its metadata (`previous`) the generation it replaced,
and the leader collects the chain behind the two newest generations of every
profile it serves (`crates/server/src/server/image_gc.rs`): the served one, which jobs and
the next round pull, and the one before it, which a job told about it before
the switch may still be pulling. When a profile's served image changes, each
older generation loses the chunks no kept generation of any profile holds,
then its manifest, so the next walk stops there. Until then a round's new
chunks (a third of the image, 3-7 GB) stayed in S3 for the 30 days of the
lifecycle: nine tenths of the bucket (12 of 14 TB on 2026-11-08) were chunks
no served manifest named.

The kept generations live in S3 as long as they are kept, whatever the
lifecycle: jobs read their chunks straight from S3, so no disk renews them,
and a chunk two generations share keeps the age of the first one that
pushed it. Every `FERRIS_CAS_S3_REFRESH_EVERY_SECS` the leader renews the
chunks, manifests and Action Cache entries of the kept generations (and the
`latest` alias) older than `FERRIS_CAS_S3_REFRESH_AFTER_SECS`, with the same
server-side copies as the CAS refresh. A blob S3 already lost is written
back from the leader's disk when it still holds it; when nobody does and
the blob belongs to a served image, the leader stops serving that image:
jobs start cold instead of failing their pull, and the profile's next round
warms from scratch instead of from a base it cannot pull either
(`rbe_warm_renewed_objects_total{outcome="repaired"|"lost"}`).

## Node prefetch: `ferris-runner prefetch`

The leader keeps on every CI node the central images the CI jobs take
(`FERRIS_PREFETCH_JOB_TEMPLATE`, `crates/server/src/server/prefetch.rs`): every
`FERRIS_PREFETCH_INTERVAL_SECS` it works out which image serves each job of
`FERRIS_PREFETCH_JOBS`, with the function `GET /api/warm-images` answers with,
and pins a Job from the template (`.k8s/ferrisrbe/rbe-prefetch-job.yaml`) to
each node of `FERRIS_PREFETCH_NODE_SELECTOR` whose `ferrisrbe.dev/prefetched`
annotation names another set of images.

```text
ferris-runner prefetch quality:build quality:test quality:lint quality:format quality:gazelle
```

For each job it runs what `job-warm` does before it mounts an image: under the
profile's lock it pulls the image into `/var/lib/ferris-central` unless it is
there, copying from the node's previous image of the profile the chunks the
two share (`image pull --base`, about three quarters of them after a producer
round), decompresses its dumps next to it, and removes the older images no job
pod has mounted.

- New nodes carry the `ferris-generation` taint, so job pods land only on
  nodes that start them warm. The leader lifts it once a prefetch succeeds on
  the node, or `FERRIS_PREFETCH_TAINT_GRACE_SECS` after the node joined, after
  which its job pods pull the images themselves.
- A new node's first prefetch takes one image, so the first jobs do not wait
  for the others: that of the job most `Pending` pods without a node that may
  run there are of, read from the `job.runner.gitlab.com/name` annotation
  GitLab Runner leaves on them or a sandbox run's `ferrisrbe.dev/job`, or the
  first of `FERRIS_PREFETCH_JOBS` with an image when none says. It opens the
  node, and the next takes the rest; a pod of another job pulls its own image
  meanwhile. Listing the pods only chooses what comes first: when it fails the
  usual order is kept.
- A failed prefetch Job holds its node until Kubernetes deletes it
  (`ttlSecondsAfterFinished`), then the leader launches another one.
- A node pulls or unpacks one image at a time, prefetch and job pods alike
  (`.pull.lock` in `FERRIS_CENTRAL_DIR`, taken after the profile's own lock):
  its disk is the limit, so two at once only make both late. A pod whose image
  is there never takes it.
- Before a pull, the images of other profiles no pod has mounted go, least
  recently pulled first, until `FERRIS_CENTRAL_MIN_FREE` is free.

## Job pods: `ferris-runner job-warm <type>`

The runner's `pre_build_script` (`.k8s/gitlab/ephemeral/runner.yaml` in Cosmos)
runs `ferris-runner job-warm $FERRIS_JOB_TYPE` as root, then
`ferris-runner prepare` checks out the job's commit in the generation's
workspace. The restored server trusts the inotify watcher
`--watchfs` gave it (the dump carries it, so no command stats every file),
and Bazel never points that watcher at the directories of `.bazelignore`: a
change there since the generation's commit, in a local module such as
`bazel/kubernetes` or the pruner that reaches the build through
`local_path_override`, would stay invisible and the job would build the
module as the generation saw it. When `git diff` between the two commits
touches such a directory `prepare` adds `common --nowatchfs` to
`/etc/bazel.bazelrc`, and every Bazel command of that job stats every file.
The producer does the same for its own `git reset`: its first replay runs
with `--nowatchfs` and the second brings the watcher back before the dump.

```mermaid
flowchart TB
  start(["job-warm TYPE"]) --> api{"FERRIS_API_URL set?"}
  api -->|no| cold(["cold start"])
  api -->|yes| q1["GET /api/warm-images?job=JOB_NAME&repo=REPO_URL"]
  q1 -->|image| pull["pull and unpack once per node into /var/lib/ferris-central<br/>under a lock; remove the profile's older unused images"]
  q1 -->|404| q2["same query with fallback=true"]
  q2 -->|404| cold
  q2 -->|image| pull
  pull --> mount
  mount["overlay xino=off,index=off<br/>at /home/podman/.cache"] --> which{"TYPE is cache,<br/>or a fallback image?"}
  which -->|no| server(["resume --only the TYPE server"])
  which -->|yes| warmfiles(["warm files, no server"])
```

A central image's server dumps are decompressed next to it
(`<image>.images`) by the first pod of the node that needs them, under the
profile's lock, or by the leader's prefetch; later pods resume from those
files read-only instead of writing gigabytes into their own scratch.

Without `FERRIS_API_URL`, the `pre_build_script`
skips `job-warm` (which would fail) and the job starts cold. A central image is refused when its `cache` metadata
is not this pod's `FERRIS_CACHE`.

```mermaid
flowchart TB
  upper["upper layer: the pod's writes"] --> ov["/home/podman/.cache<br/>overlay, xino=off"]
  lower["lower layer, read-only:<br/>a pulled central image"] --> ov
```

`xino=off` hands the lower layer's inode numbers to Bazel unchanged; with the
default the overlay may remap them and the server would reload everything.
Every warm-up adds to `ferris_job_warmups_total` and
`ferris_job_warmup_seconds_total`, labelled by type and result.

## Configuration

| Variable                              | Used by                        | Default                                                                                      | Meaning                                                                                                                                                        |
| ------------------------------------- | ------------------------------ | -------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `FERRIS_ENDPOINT`                     | `image`, `produce`, `job-warm` | required                                                                                     | gRPC endpoint                                                                                                                                                  |
| `FERRIS_TOKEN`, `FERRIS_TOKEN_ENV`    | `image`, `produce`, `job-warm` |                                                                                              | bearer token, or the name of the variable holding it (`FERRIS_CI_TOKEN` on CI)                                                                                 |
| `FERRIS_INSTANCE`                     | `image`, `produce`, `job-warm` | empty                                                                                        | REAPI instance name                                                                                                                                            |
| `FERRIS_API_URL`                      | `image pull`                   |                                                                                              | HTTP API; chunks then come straight from S3 (`job-warm` uses `FERRIS_API_URL`)                                                                                 |
| `FERRIS_CI_TOKEN`                     | `produce`, `job-warm`          |                                                                                              | bearer token of `/api/warm-leases` and `/api/warm-images`                                                                                                      |
| `FERRIS_API_URL`                      | producers, `job-warm`          | required by `produce`                                                                        | FerrisRBE HTTP API for leases and images                                                                                                                       |
| `FERRIS_ORIGINS`                      | `produce`                      | required                                                                                     | repositories the producer may clone                                                                                                                            |
| `POD_NAME`                            | `produce`                      | required                                                                                     | producer identity; the ordinal comes from the pod name                                                                                                         |
| `FERRIS_DIR`                          | producers                      | `/var/lib/ferris`                                                                            | the producers' volumes and state                                                                                                                               |
| `FERRIS_CACHE`                        | CI commands                    | `/home/podman/.cache`                                                                        | where the jobs keep their Bazel cache                                                                                                                          |
| `JOB_NAME`, `REPO_URL`                | `job-warm`, `prefetch`         | `CI_JOB_NAME`, `CI_PROJECT_URL` (one more release)                                           | the job and repository whose profile's image is mounted                                                                                                        |
| `FERRIS_JOB_USER`                     | `produce`                      | `podman`                                                                                     | user the jobs run as; the producer clones and builds as it                                                                                                     |
| `FERRIS_JOB_HOME`                     | `produce`                      | `/home/$FERRIS_JOB_USER`                                                                     | its home; `FERRIS_CACHE` of `produce` defaults to `<home>/.cache`                                                                                              |
| `FERRIS_JOB_UID`, `FERRIS_JOB_GID`    | `produce`                      | `1000`                                                                                       | its ids, which own the generation's files                                                                                                                      |
| `FERRIS_SCRATCH`                      | CI commands                    | `$FERRIS_DIR/producer-<ordinal>/scratch` (`produce`), `/scratch` (`job-warm`, `prefetch`)    | uncompressed CRIU images, one dump at a time                                                                                                                   |
| `FERRIS_CENTRAL_DIR`                  | `job-warm`, `prefetch`         | `/var/lib/ferris-central`                                                                    | central images pulled on the node                                                                                                                              |
| `FERRIS_CENTRAL_MIN_FREE`             | `job-warm`, `prefetch`         | `80G`                                                                                        | free space a pull makes room for by removing other profiles' unused images                                                                                     |
| `FERRIS_METRICS_DIR`                  | CI commands                    | `/var/lib/ferris-metrics`                                                                    | node-exporter textfile directory                                                                                                                               |
| `FERRIS_INTERVAL`                     | producers                      | 300 s                                                                                        | time between rounds                                                                                                                                            |
| `FERRIS_IDLE_GC_SECONDS`              | producers                      | 30 s                                                                                         | wait before a dump                                                                                                                                             |
| `FERRIS_POOL_SIZE`                    | producers                      | `200G`                                                                                       | size of the thin pool's data file                                                                                                                              |
| `FERRIS_BES_BACKEND`                  | `produce`                      |                                                                                              | BES the replays report to                                                                                                                                      |
| `FERRIS_CREDENTIAL_HELPER`            | `produce`                      | `ferris-runner get` with `FERRIS_CI_TOKEN`, else `/etc/rbe/rbe_credential_helper` if present | credential helper the replays pass to Bazel; a named one must exist; it gets the replay's environment, with the token in the file `FERRIS_CI_TOKEN_FILE` names |
| `FERRIS_REPLAY_ENV`                   | `produce`                      | empty                                                                                        | names of the producer's environment the replays pass on besides `PATH`, `LANG`, `LC_*`, `TMPDIR` and `TZ`                                                      |
| `FERRIS_CLONE_SUFFIX`                 | `produce`                      | empty                                                                                        | appended to the profile's repository to clone it (`.git` in Cosmos)                                                                                            |
| `FERRIS_GIT_USER`, `FERRIS_GIT_TOKEN` | producers                      |                                                                                              | git credentials for the fetches                                                                                                                                |
| `CRIU`                                | `checkpoint`, `resume`         | `criu`                                                                                       | CRIU binary                                                                                                                                                    |

## Operating it

The runner image (`//bazel/gitlab:runner.image`) is the Dockerfile's image,
built with rules_buildx, plus a Bazel layer with `snapshot` and `aspect-cli`
from the same commit. `bazel aspect deploy` publishes it as `latest` and
under the commit whenever its digest changes; the runner, its job pods and
the producer and prefetch Jobs all use `latest` and pull it every time, so a
change to the CLI ships with the manifests and scripts that use it. A dump
taken under the previous `latest` is refused by `resume` (the runner image
check) and the job starts cold until the next round dumps under the new one.

Metrics, through node-exporter's textfile collector:

| Metric                                                                                                                              | Labels           |
| ----------------------------------------------------------------------------------------------------------------------------------- | ---------------- |
| `ferris_producer_warm_seconds`, `ferris_producer_publish_seconds`, `ferris_producer_published_timestamp_seconds`                    | ordinal, profile |
| `ferris_generation_warm_seconds`, `ferris_generation_warm_ok`, `ferris_generation_dump_seconds`, `ferris_generation_unpack_seconds` | type             |
| `ferris_generation_publish_seconds`, `ferris_generation_published_timestamp_seconds`                                                |                  |
| `ferris_node_opened_timestamp_seconds`                                                                                              |                  |
| `ferris_job_warmups_total`, `ferris_job_warmup_seconds_total`                                                                       | type, result     |

The leader exports, on `/metrics` of `rbe-cache`:

| Metric                                                                           | Labels          | Meaning                                                                                   |
| -------------------------------------------------------------------------------- | --------------- | ----------------------------------------------------------------------------------------- |
| `rbe_warm_image_published_timestamp_seconds`                                     | profile         | when the image the leader serves for the profile was published                            |
| `rbe_warm_job_image_published_timestamp_seconds`                                 | job             | the same for the image each prefetched CI job gets; 0 when none serves it                 |
| `rbe_warm_rounds_total`                                                          | profile         | producer rounds that published an image                                                   |
| `rbe_warm_profile_state`                                                         | profile, state  | 1 for the state the last planning round left the profile in: `outside_cache`, `below_min_builds`, `current`, `running`, `launched` or `waiting_slot` |
| `rbe_warm_producer_launches_total`                                               | profile         | producer jobs the leader launched                                                         |
| `rbe_warm_round_chunks_total`, `rbe_warm_round_bytes_total`                      | profile, kind   | chunks of the image (`total`) and uploaded by the round (`uploaded`), bytes uploaded      |
| `rbe_warm_round_seconds_total`                                                   | profile, phase  | time the rounds spent warming (`warm`) and dumping and pushing (`publish`)                |
| `rbe_warm_collected_generations_total`                                           | profile         | generations the leader stopped serving and collected                                      |
| `rbe_warm_collected_chunks_total`, `rbe_warm_collected_bytes_total`              | profile, fate   | chunks of those generations `deleted` from the CAS or `kept` by a served one, bytes deleted |
| `rbe_node_group_nodes`                                                           | nodegroup       | nodes of each node group the leader sizes                                                 |

The round figures travel in the `round` field of the image a producer
announces with its lease.

| Symptom                                                          | Likely cause                                                                    |
| ---------------------------------------------------------------- | ------------------------------------------------------------------------------- |
| producer pods crash-loop printing the usage                      | the pinned `ferris-server` predates a command the manifests use                 |
| job log `ferris: no generation for <type>, this job starts cold` | no central image for the job                                                    |
| a resumed job loads thousands of packages                        | files copied instead of snapshotted, or an overlay without `xino=off`           |
| the client prints `startup options are different` and restarts   | the replay's startup options differ from the job's, such as rc files read twice |
| `warmed.replays` is false in `/api/warm-profiles`                | the producer's replay does not fall in the profile it leased                    |
| `resume` refuses the CPU                                         | the dump was made on another Graviton family                                    |
| `resume` says the server was dumped on another runner image      | the runner image changed a file the server maps; the next dump fixes it         |
| `snapshot N was not in the pool` when a producer starts          | it drops a snapshot id left by an earlier run that the pool no longer has       |
| `generation N is still in use by a job`                          | a job pod still holds its device; it is collected once the job ends             |

## Tests

`rbe:snapshot-e2e` runs these on a privileged runner. Those that dump a
server work on a tmpfs of their own: on the job pod's overlay root, CRIU looked for the inode of every
inotify watch by walking the whole runner image (`fsnotify: overlay walk`) and
a dump did not finish in its 300 s. A dump or restore that times out reports
the end of its CRIU log.

| Script                            | Checks                                                                                                                                                                                                                            |
| --------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `local/ephemeral/volume_e2e.sh`   | a snapshot keeps the inodes and ctimes Bazel compares; a mounted snapshot stays; `destroy` leaves nothing                                                                                                                         |
| `local/ephemeral/snapshot_e2e.sh` | checkpoint (with `--watchfs`), unpack and resume in a fresh PID namespace: 0 packages loaded, and a BUILD file changed after the resume is seen                                                                                                                                                         |
| `local/ephemeral/pids_e2e.sh`     | a server restored before the floor is written starts threads at low TIDs, `checkpoint` refuses it, and its dump (criu alone) fails with -17 where one is taken; `resume` keeps every thread above 2^20 and the next dump restores over 50 live processes                 |
| `local/ephemeral/produce_e2e.sh`  | against a local FerrisRBE: a profile from five CI-like builds, `produce` publishes it, `job-warm` pulls and resumes it with 0 packages loaded                                                                                     |
| `local/ephemeral/once_e2e.sh`     | `produce --once` warms cold and publishes, only announces at the same commit, after a new commit resumes from `warm/<profile>/latest` and uploads fewer chunks than the image holds; `job-warm` resumes it with 0 packages loaded for a client dropped as a sandbox drops it (podman, no capabilities, `no_new_privs`) |

`local/ephemeral/watchfs_run.sh` (manual, root podman) dumps a server with
and without `--watchfs` and restores each in a fresh container: the watcher
survives the dump, the first command after the restore takes no full stat,
files changed after the restore are seen, and a file of a module in a
`.bazelignore` directory changed after the restore is only seen by a command
with `--nowatchfs`, which is why `ferris-runner prepare` and the producer's
first replay use it when such a directory changed.
