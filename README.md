# FerrisRBE

Remote cache, remote execution and build event service for Bazel, in Rust,
with warm CI jobs: a producer keeps an analyzed Bazel server per CI job, dumped
with CRIU, and each job pod resumes it instead of analyzing from scratch.

Bazel is the only client it is designed and tested against.

## What it is

| Binary          | What it does |
| --------------- | ------------ |
| `ferris-server` | Remote Execution API v2 (CAS, Action Cache, ByteStream, Execution, Capabilities), Remote Asset, the Build Event Service with a web UI and an MCP endpoint over the build data, a pull-through download proxy, and the warm-job planner. Two replicas, state on disk and in S3, no database. |
| `ferris-worker` | Runs the actions the server schedules, sandboxed with bubblewrap. Workers connect to the server, so they scale in and out without registration. |
| `ferris-runner` | Runs in CI nodes and job pods: produces the warm images, prefetches them, and resumes a job's Bazel server (`prepare`, `job-warm`, `produce`, `prefetch`). |
| `ferris-cli`    | Authenticated access from a laptop: OIDC login, Bazel credential helper and a local MCP server. |
| `ferris-ci`     | CI over Radicle patches, run in FerrisRBE sandboxes. |

Everything targets Linux on arm64.

## Install

- [docs/install.md](docs/install.md): EKS with the [Helm chart](chart/README.md).
- [docs/oidc.md](docs/oidc.md): sign-in with any OpenID Connect issuer.
- [docs/github.md](docs/github.md) and [docs/ephemeral-runners.md](docs/ephemeral-runners.md): warm CI jobs on GitHub Actions or GitLab.

## Building from source

The repository is a Bazel module; CRIU, which the warm jobs dump and restore
with, builds from [`third_party/criu`](third_party/criu).

```bash
bazel build --config=linux-arm64 //...
bazel test --config=linux-arm64 //...
bazel build --config=linux-arm64 --config=lint //...   # clippy -D warnings and rustfmt
```

[`local/`](local/README.md) runs a server and a worker on a laptop;
[`conformance/`](conformance/README.md) runs remote-apis-testing's Bazel client
against it. [docs/standalone.md](docs/standalone.md) covers remote execution
for this repository itself.

## Documentation

[docs/architecture.md](docs/architecture.md) is the map: how the pieces fit,
the principles behind them, and their limits.
[docs/reapi.md](docs/reapi.md), [docs/snapshot.md](docs/snapshot.md),
[docs/sandboxes.md](docs/sandboxes.md), [docs/tenancy.md](docs/tenancy.md) and
[docs/mcp.md](docs/mcp.md) cover each part.

## License

FerrisRBE is [MIT](LICENSE). CRIU, in `third_party/criu` and in the runner
image and release archives, is GPL-2.0 (its `lib/` LGPL-2.1); see
[`third_party/criu/COPYING`](third_party/criu/COPYING). FerrisRBE runs CRIU as
a separate program and does not link it.
