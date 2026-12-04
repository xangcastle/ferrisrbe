# GitHub Actions

A job on a warm runner (GitHub Actions Runner Controller, with the FerrisRBE
runner image) uses `github/prepare` in place of `actions/checkout`.
It is referenced remotely, by repository and version, because the job has no
checkout yet for a local `./…` path to point into:

```yaml
jobs:
  build:
    runs-on: ferris-arm64
    steps:
      - uses: xangcastle/ferrisrbe/github/prepare@<version>
        with:
          job-type: build
      - run: bazel build //...
```

The action does three things:

1. It restores the job's warm generation with `ferris-runner job-warm`, run
   with `sudo`. This only happens when `job-type` is set and the runner image
   sets `FERRIS_API_URL`. The job is named `JOB_NAME` (`GITHUB_JOB` by
   default) and the repository `REPO_URL` (its GitHub URL by default), as
   the producer named the profile.
2. It checks the commit out in `$GITHUB_WORKSPACE` with
   `ferris-runner prepare`, so the later steps run where the restored server
   analyzed.
3. It adds the job's build metadata (`JOB_NAME` is `GITHUB_JOB`, `REPO_URL`
   is the repository's URL, `COMMIT_SHA` and `BRANCH_NAME`, the pull
   request's head branch on a pull request) and, when due, `--nowatchfs` to
   `~/.bazelrc`. The producer warms the profiles at the head of the default
   branch, which it learns from the builds that carry it.

`token` (by default `github.token`) authenticates the fetch through a
credential helper and is never written to `.git/config`. A later step that
fetches has to bring its own credentials.

The producer has to analyze the profile in that same path, so the profile's
workspace is the runner's `$GITHUB_WORKSPACE`, for example
`/home/runner/_work/<repo>/<repo>`. When the warm-up names another path, the
step fails, because a silent cold start would be worse. The variables the
action reads are described in `ferris-runner --help`, under `prepare`.
