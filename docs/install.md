# Installing FerrisRBE on EKS

FerrisRBE is a remote cache and remote executor for Bazel, plus warm CI jobs:
a producer keeps a dumped Bazel server per CI job, and job pods resume it
instead of analyzing from scratch. This guide installs it with the
[chart](../chart/README.md) in an EKS cluster you already have. The cache and
remote execution need no privileges; warm jobs do.

It is arm64 only: the images, the runner binaries and the measurements are
Graviton's. Each release publishes the server and worker images
(`docker.io/xangcastle/ferris-server` and `ferris-worker`, the chart's
defaults) and an archive with `ferris-runner` and the `criu` it was tested
with, for your runner image; you can also build them from this repository.

The server, the worker and `ferris-runner` are configured with `FERRIS_*`
variables. For one more release each one is also read under its former
`RBE_*` name, and the worker's `FERRIS_SERVER_ENDPOINT`, `FERRIS_CAS_ENDPOINT`,
`FERRIS_WORKDIR`, `FERRIS_WORKER_ID`, `FERRIS_WORKER_TYPE`,
`FERRIS_WORKER_LABELS`, `FERRIS_MAX_CONCURRENT` and
`FERRIS_DRAIN_TIMEOUT_SECS` under their names without the prefix; the
process warns once for each old name it reads.

## What the cluster needs

| For                         | Needs |
| --------------------------- | ----- |
| The server and the workers  | arm64 nodes, the EBS CSI driver and a storage class for the server's volumes (the `gp3` one); tested on EKS 1.37 and in kind |
| The cache in S3 (optional)  | A bucket, and a role for the server's service account through the cluster's OIDC provider (below); without it the cache lives on the replicas' disks |
| Warm CI jobs                | A namespace whose Pod Security level is `privileged`, and nodes whose kernel has dm-thin (Amazon Linux 2023 has it): the producer, the prefetch and the job pods mount `/dev` and a host directory |
| Sign-in to the UI (optional)| An OpenID Connect issuer ([oidc.md](oidc.md)) |
| CI                          | GitLab Runner with the Kubernetes executor, or GitHub's Actions Runner Controller, with a runner image of yours (below) |

The privileged pods are a requirement of warm jobs, not an option: CRIU and
the thin volumes need root on the node. What runs your repository's code
drops to the job's user without capabilities.

### The disk of CI nodes

A node that joins takes the images of its jobs before it opens to them, and
writing them is what that waits on. On Cosmos's nodes a gp3 volume at 500 MB/s
was busy 70 to 76 % for the whole prefetch, which wrote 481 MB/s on average,
while the network and the CPU had room; a larger instance with the same
volume was no faster, and an instance's own NVMe was slower than gp3 at
500 MB/s ([ephemeral-runners.md](ephemeral-runners.md#cold-start-of-a-ci-node)).
Give CI nodes gp3 with 500 MB/s or more and room for the images
(`FERRIS_CENTRAL_MIN_FREE`, 80 GB by default, is what a pull keeps free).

## 1. The bucket and its role

Create a bucket, and a role that the server's service account assumes through
the cluster's OIDC provider, with this policy (no keys):

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": ["s3:GetObject", "s3:PutObject", "s3:DeleteObject", "s3:AbortMultipartUpload", "s3:ListMultipartUploadParts"],
      "Resource": "arn:aws:s3:::<bucket>/*"
    },
    { "Effect": "Allow", "Action": "s3:ListBucket", "Resource": "arn:aws:s3:::<bucket>" }
  ]
}
```

`eksctl create iamserviceaccount` makes both the role and the service account;
then the chart uses that service account (`server.serviceAccount.create: false`
and its name). Otherwise put the role's ARN in
`server.serviceAccount.annotations` as `eks.amazonaws.com/role-arn`.

## 2. The images

```bash
bazel run --config=linux-arm64 //oci:server.arm64.image.load   # ferrisrbe/server:latest
bazel run --config=linux-arm64 //oci:worker.arm64.image.load   # ferrisrbe/worker:latest
podman push ferrisrbe/server:latest <registry>/ferrisrbe/server:<tag>
podman push ferrisrbe/worker:latest <registry>/ferrisrbe/worker:<tag>
```

For warm jobs, the runner image is the image your CI jobs already run in,
with two binaries added to its `PATH` (`/usr/local/bin`) and its jobs' user
unchanged, and `sudo` for that user: `ferris-runner`
(`bazel build --config=linux-arm64 //oci:ferris-runner.arm64`) and `criu`
(`bazel build --config=linux-arm64 @criu//:criu`). A generation is only valid in the image that
made it, so the producer, the prefetch and the jobs run that same image.

## 3. Install

```yaml
# values.yaml
server:
  image: {repository: <registry>/ferrisrbe/server, tag: <tag>}
  serviceAccount: {create: false, name: ferrisrbe}
worker:
  image: {repository: <registry>/ferrisrbe/worker, tag: <tag>}
  autoscale: {enabled: true, minWorkers: 1, maxWorkers: 8}
s3: {bucket: <bucket>, prefix: ferris/, region: <region>}
```

```bash
helm install ferrisrbe chart -n ferris --create-namespace -f values.yaml
kubectl -n ferris get secret ferrisrbe-tokens -o jsonpath='{.data.client}' | base64 -d
```

The chart made up the tokens; that one is for Bazel clients. Expose the
Service `ferrisrbe` (gRPC 9094, HTTP 8080) the way your cluster does it: the
chart has no Ingress, since gRPC needs one that speaks HTTP/2 to the backend.

## 4. Point Bazel at it

```
build --remote_executor=grpcs://<host> --remote_cache=grpcs://<host>
build --bes_backend=grpcs://<host>
build --remote_header=Authorization=Bearer <client token>
build --extra_execution_platforms=//:linux_rbe   # a platform with exec_properties OSFamily=linux
```

On a fresh EKS cluster with the images already in the registry, the first
remote build came 77 s after applying the manifests this chart came from;
in kind, 19 to 26 s after `helm install`.

## 5. Warm CI jobs

Turn them on in the chart, with your runner image and your repository as its
builds name it (`REPO_URL`, `https://`):

```yaml
runner:
  image: {repository: <registry>/ci-runner, tag: <tag>}
snapshots:
  enabled: true
  origins: [https://git.example.com/acme/monorepo]
  gitSecret: ferris-git        # user and token that may read the repository
prefetch:
  enabled: true
  jobs: [build, test]          # the CI jobs (JOB_NAME) whose images go to every CI node
  repo: https://git.example.com/acme/monorepo
  nodeSelector: workload=ci
```

Each job then runs, before its own script, as its user:

```bash
sudo -E ferris-runner job-warm build     # the generation of JOB_NAME, its server resumed
eval "$(ferris-runner prepare)"          # the commit checked out where the server analyzed, and cd there
```

`prepare` reads the job from the forge's variables (`ferris-runner prepare
--print` shows what it found) and writes the job's build metadata, which is
how the server learns the job's profile and the head of the default branch.

- **GitLab Runner** (Kubernetes executor): `privileged = true`, the runner
  image as `image`, `FERRIS_API_URL` (`http://ferrisrbe.<namespace>:8080`),
  `FERRIS_ENDPOINT` and `FERRIS_TOKEN_ENV=FERRIS_CI_TOKEN` in `environment`, the
  client token as the CI variable `FERRIS_CI_TOKEN`, host paths
  `/var/lib/ferris-central` and `/var/lib/ferris-metrics` mounted at the same
  paths, an `emptyDir` at `/scratch`, and the two lines above in
  `pre_build_script`.
- **GitHub Actions Runner Controller**: the same image, privileges and
  mounts in the runner pod, and [the prepare action](github.md) in place of
  `actions/checkout`.

The CI nodes should join tainted `ferris-generation` (`prefetch.taint`): the
leader lifts it once their prefetch succeeded, so jobs only land on nodes
that start them warm.

## Checking an installation

`local/eks/run.sh` checks all of the above against a cluster: the first
remote build and its time, the tokens, a build while the leader goes, the
cache, and warm jobs on bazel-skylib (the producer on one node, the prefetch
on another, 20 jobs that resume there, a sandbox run). `run.sh kind` does it
in a kind cluster of its own. On EKS, `local/aws-spike/spike.sh eks --yes`
makes a clean cluster, bucket and registry, all tagged; `run.sh images eks`
pushes the images there and `run.sh eks` installs the chart and checks it;
`spike.sh down eks` deletes it all. With the chart it has run in kind only:
the EKS run, meant to take under 15 minutes once the cluster exists, is
still to be done.
