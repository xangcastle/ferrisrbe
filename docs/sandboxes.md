# Agent sandboxes

An agent harness (`tools/coder`) asks FerrisRBE for a sandbox: a pod on a CI
node that takes the warm image of a CI job (`ferris-runner job-warm`, as a job pod
does) and so starts with a restored Bazel server. Measured on a ready CI node
with the image already there: the pod starts in about a second and
`job-warm` takes 3-4 s, so the first `bazel build` answers about 5 s after the
request.

Off unless `FERRIS_SANDBOX_POD_TEMPLATE` names a pod template
(`crates/sandbox/src/sandbox.rs`).

## API

| Call                                                                                               | Answer                                                                                                                                                                                                                                                                                                                                                        |
| -------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `POST /api/sandboxes` with `{"job", "repo", "ref", "run_id", "ttl_secs"?, "command"?, "git_url"?}` | `201` and the sandbox; `400` for a request that would not make a safe pod, `429` past `FERRIS_SANDBOX_MAX`, counted one creation at a time                                                                                                                                                                                                                    |
| `GET /api/sandboxes?run_id=`                                                                       | The caller's sandboxes, or those of one run; `400` for a `run_id` that is not a label value                                                                                                                                                                                                                                                                   |
| `GET /api/sandboxes/{id}`                                                                          | The sandbox: `state` is `pending`, `warming`, `ready`, `stopping`, `succeeded` (a run only) or `failed`; `endpoint` is `http://<pod IP>:<FERRIS_SANDBOX_PORT>` once `ready`; `reason` says why it is pending or failed; `run`, `started_at` once its container started, `exit_code` and `finished_at` once it ended; `cause` says why it ended or is stopping |
| `GET /api/sandboxes/{id}/log`                                                                      | Its container's output as text, the last 10 MiB at most, while the pod exists                                                                                                                                                                                                                                                                                 |
| `DELETE /api/sandboxes/{id}`                                                                       | `204`                                                                                                                                                                                                                                                                                                                                                         |

A sandbox is `ready` when the template's readiness probe passes, so the
template decides what ready means (Bazel restored, the agent serving).
Any pod without the sandbox label is `404`.

## Where the code comes from

`repo` names the repository as CI does (`CI_PROJECT_URL`, `https://`): it
picks the warm profile and so the generation the pod starts from. `git_url`
(`git://` or `https://`), when set, is where `sandbox.sh` fetches `ref` and
`main` from instead, without credentials, and becomes the checkout's
`origin`; the Radicle CI node serves
`git://radicle-ci.radicle.svc.cluster.local/<rid>` to the `gitlab`
namespace (`.k8s/radicle/README.md`). Without it the pod fetches `repo` with
the producers' read-only token, as before.

## Runs

A request with `command` (1-64 arguments) is a run, what a CI job is: the
pod's first container gets the command as its `args` and loses the
template's readiness probe, so the template's entrypoint warms as for an
agent and then execs the command (`sandbox.sh` does `exec "$@"`), and the
run is `ready` while it executes. The pod ends with the command: `succeeded`
on exit 0, `failed` otherwise, with `exit_code`. An agent whose pod ends is
`failed` whatever its exit code, as before runs existed.

`cause` is what a caller decides by, for a run that is `stopping`,
`succeeded` or `failed`:

| `cause`       | Why                                                                                                                                   |
| ------------- | ------------------------------------------------------------------------------------------------------------------------------------- |
| `command`     | Its container ended by itself, with the command's `exit_code`                                                                         |
| `evicted`     | The cluster took the pod away: an eviction, a preemption, a kubelet that shut down, ran short of memory or disk, or refused the pod   |
| `node_lost`   | Its node went away or stopped reporting                                                                                               |
| `oom`         | Killed for using more memory than its limit                                                                                           |
| `deadline`    | It ran past its TTL                                                                                                                   |
| `start_error` | Its container could not start                                                                                                         |
| `cancelled`   | `DELETE` was called on it                                                                                                             |

What came first counts, from the container's `finishedAt`, the pod's
`DisruptionTarget` condition and the `ferrisrbe.dev/cancelled` annotation
`DELETE` leaves: a run that ended before its pod was evicted or deleted keeps
its state and `command`, also while the pod goes. In the same second an exit
code of 0 counts as the command's and any other as the interruption's. There
is no cause when the status does not say, as for a pod somebody deleted
without this API.

The leader keeps a finished run `FERRIS_SANDBOX_RUN_RETENTION_SECS` (600)
after it ended, so its caller reads the exit code and `/log`; the log goes
with the pod. `local/kind/runs.sh` checks all of this on the kind
stack.

Only a Keycloak token whose realm roles include `FERRIS_SANDBOX_ROLE` may call
these endpoints (`403` otherwise), and it reaches only the sandboxes it
created (the `owner` annotation): another owner's answers `404`, as a
missing one does, so ferris-ci and the coder harness, which share the role,
neither read nor delete each other's. A tenancy operator
(`FERRIS_TENANT_OPERATOR_ROLE`) reaches everyone's. Without HTTP auth
(`FERRIS_AUTH_ENABLED` off, the local stack) they are open, like the rest of
`/api/`.

## Lifetime

The pod carries its TTL (`ttl_secs`, within one minute and
`FERRIS_SANDBOX_MAX_TTL_SECS`, default `FERRIS_SANDBOX_DEFAULT_TTL_SECS`) as
`activeDeadlineSeconds`: the kubelet stops it even if the harness and this
server are gone. The leader deletes stopped sandboxes every minute, a run
once its retention passed.

## Template

A `v1` Pod as JSON, read on every request. The server adds a generated name
(`ferris-sandbox-…`), the labels `app.kubernetes.io/component=agent-sandbox`
and `ferrisrbe.dev/run`, the annotations `ferrisrbe.dev/job`, `ref`, `owner`
and `expires-at`, `restartPolicy: Never`, the deadline, and in its first
container `JOB_NAME`, `REPO_URL` (also as `CI_JOB_NAME` and `CI_PROJECT_URL`
for one more release), `FERRIS_SANDBOX_REF` and
`FERRIS_SANDBOX_RUN`. The rest (image, node selector, tolerations, volumes,
resources, readiness probe) comes from the template, the same as a CI job
pod's (`.k8s/gitlab/ephemeral/runner.yaml`).

A run drops what the template's `ferrisrbe.dev/agent-only` annotation lists,
as JSON: `{"volumes": [...], "env": [...]}`, the volumes with their init
containers and mounts, and the environment variables, a trailing `*` being a
prefix. Cosmos lists OpenCode's `coder` volume, `OPENCODE_*` and
`VIOLET_API_KEY`; a template without the annotation gets that same list,
with a warning, until the next release.

## Bazel inside a sandbox

The restored server only answers warm when every command matches the
options it was started and analyzed with. Measured on the `quality:build`
profile (2026-11-11):

- Every verb as `bazel --output_base=$HOME/.cache/bazel/_bazel_podman/build
  <verb> --config=rbe`: a build on main is 2-4 s. Without `--config=rbe`
  Bazel discards the analysis (108 s).
- `run --config=rbe` (`//:format`, `//:gazelle`) shares the server; a
  separate output base starts cold in every sandbox (95 s).
- `query` makes the next build reload every package (10-26 s); `cquery`
  does not.
- Formatting the whole tree is 255 s; `run //:format -- <files>` 7 s.
