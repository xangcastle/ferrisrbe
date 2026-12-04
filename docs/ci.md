# ferris-ci: CI for Radicle patches

`//:ci` is the CI broker for the patches a Radicle CI node replicates. It
runs beside that node, in the same pod,
with its control socket and `RAD_HOME`, and needs no UI: the outcome is a
comment on the patch revision, signed with the node's identity.

1. It subscribes to the node's events (`{"command":"subscribe"}` on
   `/root/.radicle/node/control.sock`, what `rad node events` prints).
2. On a `refsFetched` event that updates a patch COB
   (`refs/cobs/xyz.radicle.patch/<id>`) of a configured repository, it reads
   the patch with `rad cob show` and takes its newest revision, if the patch
   is a draft or open. Merged and archived patches get no CI.
3. Each job of the repository becomes a sandbox run
   ([sandboxes.md](sandboxes.md)) on the revision's head: `repo` picks the
   warm profile, `git_url` (the node's git-daemon) is where the run fetches
   the head from. A revision head runs once per process.
4. It waits for every run and comments the outcome with
   `rad patch comment <revision> --repo <rid>`: a line per job, the exit
   code of the failed ones and the last 40 lines of their log.

## Settings

| Variable                                                                 | Meaning                                                                          |
| ------------------------------------------------------------------------ | -------------------------------------------------------------------------------- |
| `FERRIS_API_URL`                                                         | FerrisRBE's HTTP API                                                             |
| `FERRIS_CI_JOBS`                                                         | The jobs file, below                                                             |
| `FERRIS_CI_SOCKET`                                                       | The node's control socket (`/root/.radicle/node/control.sock`)                   |
| `FERRIS_CI_RAD`                                                          | The `rad` executable (`rad`)                                                     |
| `FERRIS_CI_TOKEN_URL`, `FERRIS_CI_CLIENT_ID`, `FERRIS_CI_CLIENT_SECRET` | OIDC client credentials with the sandbox role; without them no token is sent     |
| `FERRIS_CI_QUEUE_TIMEOUT_SECS` | How long a run may wait for room in the quota and for a node before ferris-ci deletes it (3600) |
| `FERRIS_CI_RUN_TIMEOUT_SECS` | How long it may run from then on (3600); without `ttl_secs` the pod's TTL is 10 minutes longer |
| `MATTERMOST_API_BASE`, `MATTERMOST_BOT_TOKEN`, `MATTERMOST_CI_CHANNEL_ID` | The bot and the CI channel; without all three there are no posts                |
| `FERRIS_CI_MAX_RUNS`                                                     | How many runs it keeps at once (2); a full quota (`429`) waits                   |

FerrisRBE's sandbox quota (`FERRIS_SANDBOX_MAX`) is shared with its other users:
when it is full, ferris-ci asks again with backoff until the queue timeout
instead of failing the revision. Runs over `FERRIS_CI_MAX_RUNS` wait in
ferris-ci itself, without a limit.

A FerrisRBE that cannot answer (a network error, a 5xx, a leader change) is
asked again for up to 2 minutes before the run ends in error. A creation whose
answer was lost is looked up by its `run_id` before it is sent again, so it
never runs twice.

The jobs file maps each RID to the repository as CI names it, where the runs
fetch from, and its jobs:

```json
{
  "rad:z4B9yQAAPALKvH4CQ7DiQbmbZXXqE": {
    "repo": "https://git.example.com/acme/monorepo",
    "git_url": "git://radicle-ci.radicle.svc.cluster.local/z4B9yQAAPALKvH4CQ7DiQbmbZXXqE",
    "jobs": [
      { "name": "check", "job": "quality:build", "command": ["git", "log", "-1"] }
    ]
  }
}
```

## Attempts

A run the cluster interrupts starts again, up to 3 attempts with 15 s and 60 s
between them, which leave its place in `FERRIS_CI_MAX_RUNS` to others. What
interrupts it is its sandbox's `cause` ([sandboxes.md](sandboxes.md)) being
`evicted` or `node_lost`, or its pod going away without having said why while
it stopped; a pod that is still stopping after 60 s counts as gone. Nothing
else starts again: a command that fails, runs out of memory or of time would
do it again, and `cancelled` was somebody's decision. Flaky tests are Bazel's
(`--flaky_test_attempts`).

A job's `retry` says which of its interrupted runs do:

| `retry`        | Starts again                                                               |
| -------------- | -------------------------------------------------------------------------- |
| `infra`        | Any interrupted run; the default                                           |
| `before_start` | Only one whose container never started, for commands that cannot run twice |
| `never`        | None                                                                       |

Each attempt is a sandbox with its own `run_id`, the first's plus `-a2` or
`-a3`, and they are the only state: a restarted ferris-ci follows the latest
whose pod is left. A pod somebody deletes while it is still pending, or that
goes away within one poll, can only look gone, and starts again.

The report and the Mattermost post say it: `passed on the second attempt:
evicted from <node> after 3m07s`, or every interruption when none of the three
ended. While it waits the post shows `retrying (2/3)`. A restarted
ferris-ci knows which attempt it followed, not what interrupted the earlier
ones.

## Retrying by hand

A delegate of the repository comments on the revision under CI, the newest of
the patch:

```bash
rad patch comment <revision> --message "/retry"        # the jobs that did not pass
rad patch comment <revision> --message "/retry build"  # that job, passed or not
```

ferris-ci answers each of them once, with the report of what ran or with why
nothing did: the jobs of that head have not all ended, another retry of it
runs, no job has that name, or all passed. Ask again after that. The answer's
first line, `ferris ci retry <comment> · <head>`, is how a restarted ferris-ci
knows it answered; a retry it was running is followed, as any run. It leaves
alone the comments of anyone else, edited ones and those on older revisions,
and answers nothing when it cannot tell its own Node ID.

A job did not pass when the last report on the head that lists it, the initial
one or a retry's, says so. The delegates are the repository's
(`rad inspect --identity`).

## Mattermost

With the `MATTERMOST_*` settings it keeps one post per patch in the CI
channel (`src/ci/board.rs`): a section per revision, newest first, with a
job table it edits as each run moves (`queued` and why, `warming`, `running`,
then ✅ or ❌), and a reply in the thread for each failed job with the end of
its log. The post carries its state in its props (`ferris_ci`) and the
hashtag `#ciradicle<rid><patch>`, by which a restarted ferris-ci finds it
and keeps editing it. The bot must be a member of the channel.

## Testing it

Its unit tests cover the reports, the attempts, the retries and the post.
An end-to-end test against real Radicle nodes in podman, with a fake sandbox
API, needs a Radicle build and is kept in the monorepo FerrisRBE grew in.
