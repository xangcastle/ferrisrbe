# FerrisRBE Helm chart

The server (a StatefulSet whose replicas elect a leader over a `Lease`), a
worker Deployment, their Services and the namespace Role the election needs;
optionally, the templates of the Jobs that warm CI images: the producer and
the prefetch, and the sandboxes' pod template. The installation guide, with
what the cluster and the CI need, is [install.md](../docs/install.md).

```bash
helm install ferrisrbe chart -n ferris --create-namespace \
  --set s3.bucket=my-bucket --set s3.region=eu-west-1
```

`local/clean/e2e.sh` installs it in kind with [its values](../local/clean/values.yaml)
and checks a remote build, the tokens, a leader change and the cache.

## What gets created

With the release `ferrisrbe` (other names get a `-ferrisrbe` suffix unless
they contain it):

| Object                       | Purpose                                                        |
| ---------------------------- | -------------------------------------------------------------- |
| StatefulSet `ferrisrbe`      | The server, `/data` on a volume per replica                    |
| Service `ferrisrbe`          | gRPC 9094 and HTTP 8080 of the leader: Bazel and the UI use it |
| Service `ferrisrbe-data`     | gRPC of every Ready replica: the workers' CAS                  |
| Service `ferrisrbe-peers`    | Headless, the StatefulSet's                                    |
| Deployment `ferrisrbe-worker`| Runs actions                                                   |
| Role `ferrisrbe-leader`      | `leases` (create, and get/update of its own) and `pods` (get, list, patch: the leader labels itself `role=leader`) |
| Secret `ferrisrbe-tokens`    | `client`, `worker` and `readonly` tokens, made up at install when `auth.existingSecret` is empty, kept on upgrade and uninstall |

Bazel points at the leader Service:

```
build --remote_executor=grpcs://<host> --remote_cache=grpcs://<host>
build --remote_header=Authorization=Bearer <client token>
```

The chart has no Ingress: gRPC needs one that speaks HTTP/2 to the backend,
and that depends on the cluster's controller.

## Values

| Value                                                                                                | Default                                         | Meaning                                                                                                            |
| ---------------------------------------------------------------------------------------------------- | ----------------------------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| `edition`                                                                                            | `pro`                                           | `community` leaves warm images (`snapshots`, `prefetch`) off even when enabled, and the leader says so in its log  |
| `server.image.repository` / `tag`                                                                    | `docker.io/xangcastle/ferris-server` / `latest` |                                                                                                                    |
| `server.replicas`                                                                                    | `2`                                             | One leads; the rest serve the CAS and take over                                                                    |
| `server.cacheMaxSizeGB`                                                                              | `40`                                            | Disk cache per replica; keep it under `persistence.size`                                                           |
| `server.persistence.size` / `storageClass`                                                           | `50Gi` / the cluster's default                  |                                                                                                                    |
| `server.service.type`                                                                                | `ClusterIP`                                     | `grpcNodePort` and `httpNodePort` with `NodePort`                                                                  |
| `server.env`                                                                                         | `{}`                                            | More variables as a map, e.g. `FERRIS_BES_MAX_RETENTION_DAYS: 7`                                                   |
| `server.extraEnv` / `envFrom`                                                                        | `[]`                                            | Kubernetes `env` entries and `envFrom` sources                                                                     |
| `server.resources`, `nodeSelector`, `tolerations`, `affinity`, `imagePullSecrets`                    | empty                                           |                                                                                                                    |
| `worker.enabled`                                                                                     | `true`                                          |                                                                                                                    |
| `worker.replicas`                                                                                    | `1`                                             | Ignored with `worker.autoscale.enabled`                                                                            |
| `worker.maxConcurrent`                                                                               | `4`                                             | Actions at once per worker                                                                                         |
| `worker.platform`                                                                                    | `os=linux,arch=arm64`                           | Labels matched against an action's platform                                                                        |
| `worker.network`                                                                                     | `off`                                           | Actions get no network unless their platform says `Network=on`                                                     |
| `worker.workspace.sizeLimit`                                                                         | none                                            | Of the emptyDir where actions run                                                                                  |
| `worker.env`, `extraEnv`, `resources`, `nodeSelector`, `tolerations`, `affinity`, `imagePullSecrets` | empty                                           |                                                                                                                    |
| `s3.bucket`                                                                                          | none                                            | Without it the CAS lives on the replicas' disks only                                                               |
| `s3.prefix`, `s3.region`, `s3.endpoint`                                                              | none                                            | `endpoint` for S3-compatible stores                                                                                |
| `s3.allowHttp` / `virtualHostedStyle`                                                                | `false` / `true`                                | `true` / `false` for most self-hosted stores                                                                       |
| `s3.existingSecret`                                                                                  | none                                            | A Secret with `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`; without it, the pod's identity (IRSA, Pod Identity) |
| `auth.enabled`                                                                                       | `true`                                          | Bearer tokens on gRPC and the API                                                                                  |
| `auth.existingSecret`                                                                                | none                                            | A Secret with keys `client`, `worker` and optionally `readonly`, each a comma-separated token list                 |
| `auth.oidc.issuer` / `uiClient`                                                                      | none                                            | Sign-in with an OpenID Connect issuer: [oidc.md](../docs/oidc.md)                                                  |

## Scaling

Workers and nodes scale apart:

- **Workers.** With `worker.autoscale.enabled` the leader sizes the worker
  Deployment from its own queue: `ceil((queued + running) / slotsPerWorker)`
  workers between `minWorkers` and `maxWorkers`, up at once and down one
  idle worker at a time, draining it first so no running action is lost.
  The Deployment then carries no `replicas`, so an upgrade does not undo it,
  and the Role gets `deployments/scale` on that Deployment.
- **Nodes.** Your cluster's autoscaler (Karpenter, cluster-autoscaler) adds
  nodes for pending workers and jobs. On EKS with a managed node group of its
  own, `worker.autoscale.eks` lets the leader size that group instead, one
  node per `workersPerNode` workers; it needs the AWS identity of the
  service account (`server.serviceAccount.annotations`) allowed
  `eks:DescribeNodegroup`, `eks:UpdateNodegroupConfig`,
  `autoscaling:DescribeAutoScalingGroups`, `autoscaling:SetDesiredCapacity`,
  `autoscaling:TerminateInstanceInAutoScalingGroup` on that group, and
  `AWS_REGION` (`s3.region`, or `server.env`); the chart adds a ClusterRole
  on `nodes` to cordon the node it removes.

| Value                                        | Default                 | Meaning |
| -------------------------------------------- | ----------------------- | ------- |
| `worker.autoscale.enabled`                   | `false`                 | |
| `worker.autoscale.minWorkers` / `maxWorkers` | `0` / `5`               | At least one while anything is queued |
| `worker.autoscale.slotsPerWorker`            | `worker.maxConcurrent`  | |
| `worker.autoscale.scaleDownSecs`             | `180`                   | How long the target stays lower before a worker goes |
| `worker.autoscale.baseWorkers` / `burstScaleDownSecs` | `maxWorkers` / `scaleDownSecs` | Above `baseWorkers`, workers go after `burstScaleDownSecs` instead |
| `worker.autoscale.eks.cluster` / `nodegroup` / `workersPerNode` | none / none / `1` | |

CI job pods are not this chart's: the forge's runner controller (GitLab
Runner's Kubernetes executor, GitHub's Actions Runner Controller) starts
them, and the cluster's autoscaler their nodes. A node that joins with the
`prefetch.taint` opens once its prefetch succeeds, so jobs start warm; an
autoscaler that removes nodes may remove warm ones, which costs the next job
on a new node its prefetch. Cosmos runs its own scaler for that
(`tools/scaler`: GitLab's job queue and EKS managed node groups, keeping
prefetched nodes on scale-down); it is not part of FerrisRBE and the chart
does not need it.

## Warm images

With `snapshots.enabled` the leader launches a producer Job for each warm
profile whose image is behind the default branch
([snapshot.md](../docs/snapshot.md)); with `prefetch.enabled` it keeps the
images of `prefetch.jobs` on every CI node with a prefetch Job, so CI jobs
there resume a warm Bazel server without pulling. Both run in `runner.image`:
the image of your CI jobs, with `ferris-runner` and `criu` in it, because a
generation is only valid in the image that made it. The templates are a
ConfigMap, `<release>-jobs`, that the leader reads again every round.

These pods are privileged and run as root: CRIU and the image pool's block
devices need it, so the namespace's Pod Security level has to be
`privileged`. What runs your repository's code (the replays in the producer,
the jobs) drops to the job user without capabilities; the prefetch runs none.

| Value                                 | Default                          | Meaning |
| ------------------------------------- | -------------------------------- | ------- |
| `runner.image.repository` / `tag`     | none / `latest`                  | Required by either |
| `runner.binary`                       | `/usr/local/bin/ferris-runner`   | |
| `runner.cacheDir`                     | `/home/podman/.cache`            | Where your CI jobs keep Bazel's output user root and checkouts; the producer, the prefetch and the jobs must agree, and only profiles under it qualify |
| `runner.tokenSecret.name` / `key`     | the tokens Secret / `client`     | The token the Jobs report and fetch with |
| `snapshots.origins`                   | `[]`                             | Required: the repositories warmed, as their builds' `REPO_URL` |
| `snapshots.branch`                    | `main`                           | |
| `snapshots.maxJobs`                   | `4`                              | One per node at most |
| `snapshots.minBuilds` / `minAgeSecs`  | `0` / `0`                        | Builds a profile needs, and how old an image is before it is behind |
| `snapshots.poolSize` / `scratchSizeLimit` | `60G` / `16Gi`               | The image pool (sparse) and the memory for one CRIU dump |
| `snapshots.cloneSuffix`               | none                             | Appended to the origin to clone it, e.g. `.git` |
| `snapshots.gitSecret`                 | none                             | A Secret with `user` and `token` for a private origin |
| `snapshots.env`, `resources`, `nodeSelector`, `tolerations` | empty      | |
| `prefetch.jobs`                       | `[]`                             | CI job names (`JOB_NAME`), `job@key=value,...` to limit one to nodes with those labels |
| `prefetch.repo`                       | none                             | The repository of those jobs |
| `prefetch.nodeSelector`               | none                             | The CI nodes, as `key=value` |
| `prefetch.taint`                      | `ferris-generation`              | A node joining with it gets it lifted once its prefetch succeeds; empty, the prefetch tolerates no taint of its own |
| `prefetch.centralDir`                 | `/var/lib/ferris-central`        | On the node; job pods mount it read-only |
| `prefetch.env`, `resources`, `tolerations` | empty                       | |

With prefetch the chart also binds a ClusterRole on `nodes` (get, list,
patch: the taint and the annotation of what each node holds), and either adds
`jobs` (create, list) to the Role.

`local/eks/run.sh kind` installs the chart with both and checks them on
bazel-skylib: that the leader's producer publishes on one node, that its
prefetch places the image on another, and that jobs there resume it.

## Sandboxes

With `sandboxes.enabled` the API `/api/sandboxes`
([sandboxes.md](../docs/sandboxes.md)) starts pods from the chart's template:
on a CI node, in `runner.image`, the generation of the CI job the request
names restored as a job pod would, then the request's `ref` checked out and,
for a run, its `command` executed. A run is what a CI job is: it ends
`succeeded` or `failed` with the command's exit code.

The default entrypoint (`files/sandbox.sh`) runs `ferris-runner job-warm` as
root, drops to `sandboxes.jobUser` for good (no capabilities, no groups,
`no_new_privs`) and there runs `ferris-runner prepare`: the fetch of `ref`
from `git_url`, or from `REPO_URL` with `sandboxes.gitSecret`, the bazelrc
of the job and `--nowatchfs` when an ignored local module changed. It is
ready once checked out; an agent harness replaces `sandboxes.command` and
`readinessProbe` with its own.

Only a token whose OIDC roles include `sandboxes.role` may call the API
(static tokens never do), and it reaches only the sandboxes it created. The
sandboxes run code nobody reviewed, so the token they build with is a
read-only one (`readonly` of the tokens Secret, which the chart makes up
with the others): they read the Action Cache but cannot write what CI jobs
take from it. With `auth.existingSecret`, that Secret needs `readonly`.

| Value                                    | Default                    | Meaning |
| ---------------------------------------- | -------------------------- | ------- |
| `sandboxes.enabled`                      | `false`                    | Needs `runner.image` |
| `sandboxes.max`                          | `4`                        | At once |
| `sandboxes.role`                         | none                       | Without it, with auth on, nobody may call the API |
| `sandboxes.defaultTtlSecs` / `maxTtlSecs`| the server's               | The pod's `activeDeadlineSeconds` |
| `sandboxes.jobUser` / `jobHome`          | `podman` / `/home/podman`  | The user of your CI jobs in `runner.image` |
| `sandboxes.tokenSecret.name` / `key`     | the tokens Secret / `readonly` | The token the sandboxes build with; keep it read-only |
| `sandboxes.command`                      | the chart's entrypoint     | |
| `sandboxes.readinessProbe`               | `/scratch/sandbox-ready` exists | Runs drop it |
| `sandboxes.gitSecret`                    | none                       | A Secret with `user` and `token` for a private `REPO_URL`; unset before the command runs |
| `sandboxes.env`, `resources`, `nodeSelector`, `tolerations` | empty   | |

The sandboxes add `pods` (create, delete) and `pods/log` (get) to the Role.

The bucket has to exist before the server starts.

## Privileges

The server and the workers run unprivileged: the worker's container is the
isolation boundary of the actions it runs, and `FERRIS_WORKER_SANDBOX: bwrap`
in `worker.env` adds a sandbox per action (the worker refuses to start on a
node that cannot run it). The pods of `snapshots`, `prefetch` and
`sandboxes` are privileged and run as root, so their namespace's Pod
Security level has to be `privileged`; a sandbox drops to the job's user,
without capabilities, before it runs the request's code.
