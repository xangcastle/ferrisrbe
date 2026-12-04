# Crates

`crates` holds the 13 library crates `rbe_lib` was split into. Each has its
own `rust_test`; `src` keeps the binaries.

| Crate | Contents | Depends on (of these) |
| --- | --- | --- |
| `proto` | generated protobuf and gRPC types | |
| `core` | types every crate shares | |
| `kube` | in-cluster Kubernetes client | `core` |
| `fleet` | registry of connected workers | `core` |
| `sandbox` | agent sandboxes | `core`, `kube` |
| `metrics` | Prometheus metrics | `core` |
| `storage` | CAS and Action Cache | `core`, `metrics`, `proto` |
| `proxy` | pull-through download proxy | `core`, `metrics` |
| `worker` | worker runtime | `core`, `proto`, `storage` |
| `execution` | scheduling and results | `core`, `fleet`, `metrics`, `proto`, `storage` |
| `bes` | Build Event Service | `core`, `fleet`, `metrics`, `proto`, `proxy`, `sandbox`, `storage` |
| `mcp` | MCP endpoint | `bes`, `core`, `fleet`, `metrics`, `proxy`, `storage` |
| `server` | composition, crate name `rbe_server` | all of them but `worker` |

`worker` (the binary) links 237 external targets and `snapshot` 235, against
281 each before the split; `server` links 278.

## Effect on rebuilds

Measured on 2026-11-30 on one Apple laptop, local, without disk cache: the
wall time of building `server`, `worker` and `snapshot` after a one-line change
to a file. The base is the last commit with one crate; "before" has 11 crates and the
registry of workers inside `worker`; "now" is the 13 crates of today. "Release" is
the flags of `oci/release.bzl`, thin LTO and one codegen unit, which is what a
deploy builds. "Before" is one sample and "now" the mean of two; differences of
a few seconds are noise.

| Change in | fastbuild before | now | `-c opt` before | now | release before | now |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| any file, one crate (base) | 20.1 s | | 49.7 s | | not measured | |
| `core` | 16.8 s | 17.5 s | 56.4 s | 65.1 s | 174 s | 182 s |
| `worker` runtime | 13.6 s | 2.5 s | 49.0 s | 6.6 s | 176 s | 20.6 s |
| `fleet` (was `worker`) | 13.6 s | 14.5 s | 49.0 s | 50.5 s | 176 s | 146 s |
| `bes` | 12.6 s | 14.3 s | 43.6 s | 45.9 s | 150 s | 142 s |
| `server` | 6.5 s | 7.0 s | 23.4 s | 23.1 s | 83 s | 84 s |

- A change in the worker's runtime compiles two crates and nothing of the
  server. Before it compiled `execution`, `bes`, `mcp` and `server` too.
- A change in `core` compiles every crate in turn: the crates form a chain
  (`core`, `fleet`, `bes`, `mcp`, `server`, the binary) and Bazel waits for
  each `rlib` before the next.
- In release the binary `server` alone takes 50 to 54 s, the floor of any
  change in the server.
- `rules_rust` pipelined compilation shortens the chain. With it, "before" took
  103 s in release for `core`, 95 s for `worker`, 92 s for `bes` and 81 s for
  `server` (one sample); it does not clearly help in `-c opt`. It is not enabled
  and was not measured on the workers, where each metadata action is remote.
- The 7 minutes of the deploy (job 146653) are from CI and not comparable with
  these. The deploy of a change in one crate is still to be measured.
