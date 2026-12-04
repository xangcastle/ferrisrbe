# REAPI support

What FerrisRBE implements of the Remote Execution API v2 and the Remote
Asset API, and how it behaves where the spec leaves the choice to the
server. [`conformance/`](../conformance/README.md) checks it against the
Bazel 9.2 client of remote-apis-testing.

## Capabilities

| Field                              | Value                                                   |
| ---------------------------------- | ------------------------------------------------------- |
| API versions                       | 2.0 to 2.4                                              |
| Digest function                    | SHA-256 only                                            |
| Compressors                        | `IDENTITY` and `ZSTD`, in ByteStream and the batch RPCs |
| `max_batch_total_size_bytes`       | 4 MiB; larger blobs go through ByteStream               |
| Symlink absolute paths             | allowed                                                 |
| `UpdateActionResult`               | enabled                                                 |
| `SplitBlob` / `SpliceBlob`         | not supported ([why](#left-out-on-purpose))             |
| Execution and cache priority range | 0 to 1000                                               |

## `instance_name`

Without tenancy (`FERRIS_TENANT_GROUP_PREFIX` unset) it is accepted on every
RPC and otherwise ignored: every instance shares one CAS and one Action
Cache. A result written under `remote-execution` is a hit for `other` and
for `""`.

With tenancy it names the tenant an Action Cache, Execution or `FetchBlob` call acts for
(`--remote_instance_name=acme`), and may be left empty by a credential of a
single tenant. Each tenant has its own Action Cache, and identical actions
merge only within a tenant; `WaitExecution` answers `NOT_FOUND` for an
operation of another tenant. The CAS stays shared, addressed by content:
the name is accepted there and ignored.
See [tenancy.md](tenancy.md) for turning it on and what each tenant sees.

## Execution

- **Platform.** `OSFamily`, `ISA` (`arm-a64`, `x86-64`) and `Pool` select
  workers by label; `Priority=critical` queues before everything else;
  `Network` (`on`/`off`) sets the action's network access; `CPU` (cores,
  `2` or `0.5`, or millicores, `500m`) and `Memory` (bytes, or `512Mi`,
  `4Gi`, `2G`) cap what the action may use, on a worker that runs actions
  in cgroups (`FERRIS_WORKER_CGROUPS`, registered with the label `cgroups=on`);
  other workers (`cgroups=off`) run it without them. The
  names in `FERRIS_EXTRA_PLATFORM_PROPERTIES` require the worker label
  `<name>=<value>` verbatim (`CHROOT=false`). Any other property, and an
  `ISA`, `Priority`, `Network`, `CPU` or `Memory` value not listed here, is
  `INVALID_ARGUMENT`. `Action.platform` wins over the deprecated
  `Command.platform`.
- **`ExecutionPolicy.priority`.** Clamped to 0..1000; lower runs sooner.
  The queues are fair across invocations (`tool_invocation_id`): each 100
  points halve an invocation's share against one 100 points lower. There
  is no preemption: a running action is never stopped for a more urgent
  one.
- **`ResultsCachePolicy.priority`.** Accepted and ignored.
- **Cache.** `skip_cache_lookup` and `do_not_cache` are honored. A hit is
  served only when every blob it references is still in the CAS; otherwise
  it is dropped and the action runs. Only a zero exit without error is
  written to the Action Cache, once per execution, whether or not any
  client is still listening.
- **Identical actions.** An `Execute` of a digest already in flight joins
  the running operation instead of running it again.
- **Outputs.** `output_paths` (Bazel 7+) and the deprecated
  `output_files`/`output_directories`. Symlinks come back as
  `output_symlinks`.
- **stdout and stderr.** Up to 1 MiB inline (`FERRIS_INLINE_OUTPUT_THRESHOLD`),
  larger by digest. The worker keeps the first 100 MiB
  (`FERRIS_MAX_CAPTURE_SIZE`) and appends a truncation notice.
- **Status.** `OK` for any action that ran, whatever its exit code;
  `DEADLINE_EXCEEDED` when the worker killed it at its timeout, with the
  partial result; `INTERNAL` when it could not run. An action that lost
  more than `FERRIS_MAX_WORKER_LOSSES` (3) workers fails.
- **Operations.** `Execute` streams `done: false` every 500 ms and the
  result as soon as it exists; `WaitExecution` on `operations/<id>` gets
  the same response. A queued operation no client follows for
  `FERRIS_UNWATCHED_OPERATION_TIMEOUT_SECS` (60 s) is cancelled; a running one
  finishes. One queued for `FERRIS_UNSERVED_QUEUE_TIMEOUT_SECS` (600 s) while
  no connected worker could run it fails with `UNAVAILABLE`, which the
  client retries; one that only waits for a busy worker stays queued.

## CAS and ByteStream

- `FindMissingBlobs`, `BatchUpdateBlobs`, `BatchReadBlobs`, and `GetTree`
  with paging (`page_size`, 1000 by default); a missing child directory is
  left out, a missing root is `NOT_FOUND`.
- `ByteStream.Read` honors `read_offset` and `read_limit`.
- `ByteStream.Write` verifies the digest, answers after the request with
  `finish_write` without waiting for the client to close its side, and
  accepts `write_offset` 0, or the full size of a blob already stored.
  `QueryWriteStatus` reports 0 until a blob is complete, so there is no
  partial resume.
- **zstd.** `compressed-blobs/zstd/<hash>/<size>` reads and writes the blob
  as zstd; the CAS stores it uncompressed under the same digest, so a blob
  written in one form is read in either. Offsets in the resource name and
  `read_offset`/`read_limit` count uncompressed bytes. A compressed write
  answers `committed_size` with the compressed bytes received, or `-1` when
  it resumes over a blob already stored, and fails once it decompresses past
  the size its digest declares. `BatchUpdateBlobs` takes items with
  `compressor` ZSTD up to the batch limit; `BatchReadBlobs` answers zstd for
  the blobs it shrinks when `acceptable_compressors` lists it. The server
  compresses at level 1. `rbe_cas_zstd_bytes_total{direction, form}` counts
  the blob bytes (`blob`) and what crossed the wire (`wire`).

## Left out on purpose

Bazel is the only client, so a gap stays open until a Bazel flag would use
it and a measurement shows it pays.

- **`SplitBlob` / `SpliceBlob`.** Bazel 8.8 uses them under
  `--experimental_remote_cache_chunking`: blobs over 2 MiB move as FastCDC
  2020 chunks (512 KiB average, seed 0), and a `SplitBlob` that answers
  `NOT_FOUND` falls back to a whole download. Measured on the local stack
  between two consecutive main commits (`12c57f414ab` → `51e30bcf586`,
  an OCI image and a Kotlin library), the second build added
  104.6 MB to the CAS, 101.8 MB of it one gzip image layer. Chunking saves
  1.3% of that: gzip spreads any change over the whole stream. The same
  layer uncompressed chunks down to 1.2 MB (99.6%), but the layer was big
  only because it carried the Python interpreter; with the interpreter in
  its own layer (`interpreter_group` in `//bazel/oci:layer_tier`) the build
  adds 2.5 MB and chunking would save 1.9 MB more. Worth revisiting when
  large uncompressed outputs that change a little between builds show up
  in the CAS, such as tar layers left for the registry push to compress:
  chunk the blobs a build adds to the CAS against those already stored and
  compare. Implementing it means storing the spliced blob whole (the server
  must verify its digest) plus a chunk map per blob next to the Action
  Cache, so those blobs take twice their size.
- **Partial resume of `ByteStream.Write`.** Bazel resumes from
  `QueryWriteStatus` on a retry. In the week up to 2026-10-29 production
  had no failed writes outside the full disk of 2026-10-23, when the server
  rejected every write, so there is nothing to resume.
- **Digest functions other than SHA-256.** Bazel also offers BLAKE3 and
  SHA-1 (`--digest_function`), which nobody here uses; supporting another
  function touches every hash the server and workers compute and splits
  the cache between functions.
- **API versions past 2.4.** Bazel 8.8 negotiates up to 2.2 and Bazel 9 up
  to 2.11, and both only check for 2.1 (`output_paths`); a higher number
  changes nothing for Bazel.

## Remote Asset

- `FetchBlob` downloads `http(s)` URIs through the pull-through proxy and
  stores the blob in the CAS. It honors the `checksum.sri` (SHA-256)
  qualifier and `http_header:<name>` / `http_header_url:<index>:<name>`.
  When every URI fails, the reason is in the response `status`, so Bazel
  falls back to downloading itself.
- `FetchDirectory` is `UNIMPLEMENTED`, and the `Push` service is not
  served; Bazel uses neither.
