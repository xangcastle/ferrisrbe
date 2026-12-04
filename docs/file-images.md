# Design: warm images by file instead of by block

Status: proposal. Step 1 of the [plan](#plan) is done: a patched Bazel 9.3.1
that binds the digest, measured in the Podman VM (`local/bound-digest/`).
Nothing runs in CI. The decision it needs is whether CI may run a patched
Bazel (see [The stale digest](#the-stale-digest)).

## Why

A warm image today is a block image of a dm-thin volume (`snapshot.md`, Block
images in the CAS): the volume is cut into 64 MiB chunks and only chunks the
CAS lacks are uploaded. Block copies exist for one reason, invariant 1: Bazel
identifies every watched file by (inode, ctime), and only a block-level copy
keeps both.

Block chunks dedup badly. Two consecutive images of the format/gazelle profile
(`warm/fb60b8a9fd172ac8/1793259879` and `/1793261823`, 7.2 GiB of data each)
compared offline, 2026-10-29:

| Unit of dedup              | Share of the second image to upload | Bytes    |
| -------------------------- | ----------------------------------- | -------- |
| 64 MiB chunk (today)       | 86%                                 | 8.7 GiB  |
| 4 MiB chunk                | 68%                                 | 5.1 GiB  |
| 64 KiB chunk               | 60%                                 | 4.35 GiB |
| file, addressed by content | 12.8%                               | 866 MiB  |

The new files were the CRIU dump (430 MiB), `.git/objects` (401 MiB) and
`MODULE.bazel.lock` (27 MiB). None of the 195,160 files kept its inode number
between the two volumes, so smaller chunks cannot fix this: the filesystem
places the same files elsewhere. After a spot reclaim the producers upload
whole profiles again (build: 484 of 503 chunks, 9.7 GB).

## The mechanism: digests instead of (inode, ctime)

Bazel can take a file's digest from an extended attribute instead of reading
the file: startup option `--unix_digest_hash_attribute_name=<xattr>`
(`UnixFileSystem.getFastDigest`). When a file has a fast digest, its
`FileStateValue` is a `RegularFileStateValueWithDigest`, whose `equals`
compares only size and digest (`FileStateValue.java:287`), not inode or ctime.
Directories are a singleton value. So a server restored over copied files
keeps its Skyframe graph when every watched file carries its digest.

Measured in the Podman VM (Bazel 8.8.2, CRIU 4.2), a synthetic 300-package
workspace, dump, copy, restore:

| Copied                       | Flags                                                                                   | Packages reloaded |
| ---------------------------- | --------------------------------------------------------------------------------------- | ----------------- |
| workspace                    | none                                                                                    | 301               |
| workspace, `user.sha256` set | `--unix_digest_hash_attribute_name=user.sha256`                                         | 0                 |
| workspace and output base    | the same                                                                                | 306               |
| workspace and output base    | the same, plus `--noexperimental_check_external_repository_files` (`RepositoryOptions`) | 0                 |

The 306 came from external repositories that module extensions generate
(`bazel_features++version_extension+*`, host_platform); the second flag makes
Bazel stop checking files under `external/` for changes made outside Bazel,
while a repository whose definition changes is still fetched again. The flag is a common option; it must be in the jobs'
`/etc/bazel.bazelrc` and in the producers' replays alike (invariant 9).

### On Bazel 9

`getFastDigest`, `FileContentsProxy` (ctime, mtime, inode) and the client's
`server.starttime` check are the same in 9.3.1 and 10.0.0rc2. Bazel 9 adds
`FileStateValue.compareContents`, which spares an external repository a
refetch when only a file's ctime changed; a copy changes the inode as well, so
it does not help here, and the flag above is still needed. Its remote analysis
cache (`--experimental_remote_analysis_cache`) is no alternative to CRIU: Bazel
ships it with an in-memory store only.

On 9.3.1 the output user root needs digests too, not only the workspace. With
the output base's `external/` covered by the flag, the install base and
`cache/` (repository and repo contents caches) still reload packages when
copied without them:

| Copied with xattrs (all of it copied)    | Packages reloaded |
| ---------------------------------------- | ----------------- |
| workspace only                           | 0                 |
| output user root, none of it tagged      | 5                 |
| output user root, only `install/` tagged | 4                 |
| output user root, only `cache/` tagged   | 2                 |
| output user root, all of it tagged       | 0                 |

Bazel reads a file's xattr when it first sees the file, so files it creates
(fetched repositories, the install base) get their digests only after a
restart: the producer has to build, stop the server, tag the volume and build
again before the dump.

## The stale digest

The xattr is trusted blindly. In the same VM:

- `git checkout` and `sed -i` replace the file, so the xattr is gone and Bazel
  reads the contents: correct.
- A write in place (`>`, `O_TRUNC`, what most formatters and code generators
  do) keeps the old xattr: Bazel took the old digest and **built the old
  output**.

An overlay does not help: copy-up keeps xattrs. CI cannot rely on no tool ever
writing in place, so the mechanism is unsafe as Bazel ships it.

### Proposed fix: bind the digest to (size, mtime)

A Bazel patch to `UnixFileSystem.getFastDigest`
(`local/bound-digest/bazel-9.3.1.patch`, 30 lines): the attribute holds the
digest followed by the size and the mtime in milliseconds, both 64-bit
big-endian, and the digest counts only while the file's `stat` still gives
that size and mtime; otherwise `getFastDigest` returns null and Bazel falls
back to its usual path for that one file. Milliseconds are what Bazel's JNI
`stat` returns, the same precision its own `FileContentsProxy` uses. An
attribute holding the bare digest is trusted as before. A write in place moves
the mtime, so its package reloads and nothing builds from a stale digest.
Binding ctime is not possible: setting the xattr itself changes ctime.

Measured with `local/bound-digest/e2e.sh` (Bazel 9.3.1, the workspace and the
whole output user root tagged and copied, dump and resume with CRIU 4.2):

| Bazel                | xattr               | Packages reloaded | Same-size write in place |
| -------------------- | ------------------- | ----------------- | ------------------------ |
| 9.3.1                | none                | 305               | new output               |
| 9.3.1                | digest              | 0                 | **old output**           |
| 9.3.1 with the patch | digest, size, mtime | 0                 | new output               |

With the patch, a `touch` alone reloads that one package; a same-size write
whose mtime is then restored still builds the old output, the residual risk
below.

What remains is the trust git, make and ccache already place in (size, mtime):
a tool that writes and then restores the mtime (`touch -r`, `rsync -t`, tar
extraction) of a same-size file defeats it. That is the residual risk to
accept.

The patch is small, but it means CI builds and distributes its own Bazel
binary, and jobs and producers must use it (invariant 9). Laptops never resume
a server and can stay on upstream. The same semantics are worth proposing
upstream as an option of `--unix_digest_hash_attribute_name`.

## The design

1. **Image format.** An image is a REAPI `Tree` in FerrisRBE's CAS: every
   directory, file digest, mode, mtime and symlink of the volume, the CRIU
   dump included as ordinary files. Files are CAS blobs, so dedup is by
   content across generations, profiles and nodes with no new storage code.
2. **Push** (`ferris-runner produce`). After the warm-up, stop the servers, set
   the xattr on every file of the volume, digesting only files whose (inode,
   size, mtime) changed since the last push, and replay again so the servers
   read them; then dump, `FindMissingBlobs`, upload the rest, then the `Tree`.
3. **Pull** (`ferris-runner job-warm`, `ferris-runner prefetch`). Materialize the tree
   into a node-local directory, reusing by hard link every file whose digest
   an earlier generation on the node already has, and setting mtimes from the
   tree, so the producer's xattrs still bind; then the job's overlay over it as
   today. Inode identity no longer
   matters, so `xino=off` and the per-generation dm-thin snapshot go away.
4. **What goes away.** dm-thin pools and their sizing, `e2image`, the block
   image format and its sparse handling. CRIU, the PID floor, the CPU check
   and the runner image check stay.

Costs to measure before committing to it: materializing ~195k files on a node
(the hard links bound it to the new ones), digesting the volume on every push
(bounded by the stat cache), and the xattrs on every file of the workspace and
output base.

## Plan

| Step | Change                                                                                                                                                    | Done when                                                                               |
| ---- | --------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------- |
| 1    | Bazel 9.3.1 with the (size, mtime) binding, built in the VM (done, `local/bound-digest/`)                                                                 | the table above gives 0 packages, and an in-place write rebuilds the new output         |
| 2    | that binary, on the Bazel version CI migrates to, for CI: built by a pipeline, published to the generic package registry, selected by bazelisk in CI only | `rbe:snapshot-e2e` passes on it                                                         |
| 3    | `snapshot tree push\|pull` next to `image push\|pull`                                                                                                     | a production profile pushed both ways, upload sizes compared on consecutive generations |
| 4    | producers publish both formats; `job-warm` takes the tree when there is one                                                                               | jobs resume from trees with 0 packages loaded for a week                                |
| 5    | the block path removed                                                                                                                                    |                                                                                         |
