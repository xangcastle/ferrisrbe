//! A job's run on a revision, over as many attempts as the cluster makes it
//! take: one the cluster interrupted (its node reclaimed, an eviction) starts
//! again, one whose command ended does not. The attempts leave no state but
//! their pods, which a restarted ferris-ci finds by their `run_id`.

use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::board::elapsed;
use crate::config::{Job, Repo};
use crate::sandbox::{Client, Interruption, Outcome, Progress, Timeouts, TTL_SLACK};

/// How many times a run is started at most.
pub const ATTEMPTS: u32 = 3;
/// The waits before the second attempt and the third.
pub const ATTEMPT_WAITS: [Duration; ATTEMPTS as usize - 1] =
    [Duration::from_secs(15), Duration::from_secs(60)];
/// The longest Kubernetes label value.
const MAX_LABEL: usize = 63;

/// Which interrupted runs of a job start again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Retry {
    /// Any.
    #[default]
    Infra,
    /// One whose container never started: the command is not idempotent.
    BeforeStart,
    /// None.
    Never,
}

impl Retry {
    fn covers(self, interruption: &Interruption) -> bool {
        match self {
            Self::Infra => true,
            Self::BeforeStart => !interruption.started,
            Self::Never => false,
        }
    }
}

/// An attempt the cluster interrupted, and how long it lasted, the wait for a
/// node included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interrupted {
    pub interruption: Interruption,
    pub lasted: Duration,
}

/// How a run ended, and what it took.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    pub outcome: Outcome,
    /// The attempt that ended it, counted from 1.
    pub attempt: u32,
    /// The attempts interrupted on the way; a restarted ferris-ci does not
    /// know those before the one it followed.
    pub interrupted: Vec<Interrupted>,
}

impl Ended {
    /// The end of a run that was not interrupted.
    pub fn at_once(outcome: Outcome) -> Self {
        Self {
            outcome,
            attempt: 1,
            interrupted: Vec::new(),
        }
    }

    /// What there is to say of it besides passed or failed: the exit code or
    /// the error, and its attempts when there was more than one.
    pub fn detail(&self) -> String {
        let interruptions = self
            .interrupted
            .iter()
            .map(|i| {
                let lasted = u64::try_from(i.lasted.as_millis()).unwrap_or(u64::MAX);
                format!("{} after {}", i.interruption, elapsed(lasted))
            })
            .collect::<Vec<_>>()
            .join("; ");
        let known = if interruptions.is_empty() {
            String::new()
        } else {
            format!(": {interruptions}")
        };
        let which = match self.attempt {
            2 => "second",
            _ => "third",
        };
        let why = match &self.outcome {
            Outcome::Passed if self.attempt == 1 => return String::new(),
            Outcome::Passed => return format!("passed on the {which} attempt{known}"),
            Outcome::Interrupted if self.attempt == 1 => {
                return format!("interrupted{known}, not retried")
            }
            Outcome::Interrupted => return format!("{} attempts interrupted{known}", self.attempt),
            Outcome::Failed {
                exit_code: Some(code),
                ..
            } => format!("exit {code}"),
            Outcome::Failed {
                reason: Some(reason),
                ..
            } => reason.clone(),
            Outcome::Failed { .. } => "failed".into(),
            Outcome::Error(e) => e.clone(),
        };
        match self.attempt {
            1 => why,
            _ => format!("{why}, on the {which} attempt{known}"),
        }
    }
}

/// The run of a job on a revision.
#[derive(Debug, Clone)]
pub struct Run {
    /// The sandbox request, without its `run_id`.
    body: Value,
    /// What the run is of; its attempts' ids come from it.
    name: String,
    retry: Retry,
    /// What its ids end in before the attempt: the retry it is, if one.
    suffix: String,
}

impl Run {
    /// The run of `job` on `head`, a revision of `patch` of `rid`, that may
    /// run for `run_timeout`.
    pub fn new(
        repo: &Repo,
        job: &Job,
        rid: &str,
        patch: &str,
        head: &str,
        run_timeout: Duration,
    ) -> Self {
        let short = |s: &str, n: usize| s.chars().take(n).collect::<String>();
        Self {
            body: json!({
                "job": job.job,
                "repo": repo.repo,
                "ref": head,
                "command": job.command,
                "git_url": repo.git_url,
                "ttl_secs": job
                    .ttl_secs
                    .unwrap_or_else(|| (run_timeout + TTL_SLACK).as_secs()),
            }),
            name: format!(
                "ci-{}-{}-{}-{}",
                short(rid.trim_start_matches("rad:"), 6),
                short(patch, 7),
                short(head, 7),
                job.name
            ),
            retry: job.retry,
            suffix: String::new(),
        }
    }

    /// The same run, asked for again by the comment `id`.
    pub fn again(mut self, id: &str) -> Self {
        self.suffix = format!("-r{}", id.get(..7).unwrap_or(id));
        self
    }

    /// The `run_id` of its attempt `attempt`, counted from 1.
    pub fn id(&self, attempt: u32) -> String {
        match attempt {
            1 => label(&self.name, &self.suffix),
            n => label(&self.name, &format!("{}-a{n}", self.suffix)),
        }
    }

    pub fn request(&self, attempt: u32) -> Value {
        let mut request = self.body.clone();
        request["run_id"] = json!(self.id(attempt));
        request
    }
}

/// `name` and `suffix` as a label value: `name` as it is when it can be one
/// next to `suffix`, or else what fits of it and a hash of all of it, so two
/// names never make the same label by losing what tells them apart.
fn label(name: &str, suffix: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    let whole = name.chars().all(plain) && name.ends_with(|c: char| c.is_ascii_alphanumeric());
    if whole && name.len() + suffix.len() <= MAX_LABEL {
        return format!("{name}{suffix}");
    }
    let hash = format!("-{:08x}", fnv1a(name.as_bytes()));
    let mut kept: String = name
        .chars()
        .map(|c| if plain(c) { c } else { '-' })
        .take(MAX_LABEL - hash.len() - suffix.len())
        .collect();
    while kept.ends_with(|c: char| !c.is_ascii_alphanumeric()) {
        kept.pop();
    }
    format!("{kept}{hash}{suffix}")
}

/// FNV-1a: the same in every build, as a restarted ferris-ci computes it again.
fn fnv1a(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5, |hash, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
    })
}

impl Client {
    /// Runs `run` to its end: each attempt once one of the broker's runs is
    /// free and within `timeouts`, another after a wait while the cluster
    /// interrupts it and its job's policy allows it. An attempt an earlier
    /// ferris-ci started, the latest whose pod is left, is followed instead.
    /// `progress` hears each new state of an attempt and each new reason it
    /// waits.
    pub async fn run_observed(
        &self,
        run: &Run,
        timeouts: Timeouts,
        progress: &(dyn Fn(&Progress) + Send + Sync),
    ) -> Ended {
        let mut ended = Ended::at_once(Outcome::Interrupted);
        ended.outcome = match self.attempts(run, timeouts, progress, &mut ended).await {
            Ok(outcome) => outcome,
            Err(e) => Outcome::Error(format!("{e:#}")),
        };
        ended
    }

    async fn attempts(
        &self,
        run: &Run,
        timeouts: Timeouts,
        progress: &(dyn Fn(&Progress) + Send + Sync),
        so_far: &mut Ended,
    ) -> anyhow::Result<Outcome> {
        let mut permit = self.permit().await;
        let (mut attempt, mut followed) = self.latest(run).await?;
        loop {
            so_far.attempt = attempt;
            let request = run.request(attempt);
            let asked = Instant::now();
            let ended = self
                .attempt(&request, attempt, followed.take(), timeouts, progress)
                .await?;
            let Some(interruption) = ended.interruption else {
                return Ok(ended.outcome);
            };
            so_far.interrupted.push(Interrupted {
                interruption: interruption.clone(),
                lasted: asked.elapsed(),
            });
            if attempt >= ATTEMPTS || !run.retry.covers(&interruption) {
                return Ok(ended.outcome);
            }
            drop(permit);
            let wait = self.attempt_waits[attempt as usize - 1];
            tracing::warn!(
                "run {}: {interruption}, attempt {} in {wait:?}",
                run.id(attempt),
                attempt + 1
            );
            attempt += 1;
            progress(&Progress {
                sandbox: "",
                state: "retrying",
                reason: Some(&interruption.to_string()),
                node: interruption.node.as_deref(),
                attempt,
            });
            tokio::time::sleep(wait).await;
            permit = self.permit().await;
        }
    }

    /// The latest attempt of `run` whose sandbox the API keeps, and it, or the
    /// first attempt.
    async fn latest(&self, run: &Run) -> anyhow::Result<(u32, Option<String>)> {
        for attempt in (1..=ATTEMPTS).rev() {
            if let Some(id) = self.existing(&run.id(attempt)).await? {
                tracing::info!("following {id}, attempt {attempt} of {}", run.id(1));
                return Ok((attempt, Some(id)));
            }
        }
        Ok((1, None))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};

    use axum::extract::{Path, Query, State};
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::{Json, Router};

    pub fn job(name: &str) -> Job {
        Job {
            name: name.into(),
            job: "quality:build".into(),
            command: vec!["git".into(), "log".into(), "-1".into()],
            ttl_secs: None,
            retry: Retry::Infra,
        }
    }

    pub fn run(name: &str) -> Run {
        run_of(&job(name))
    }

    fn run_of(job: &Job) -> Run {
        let repo = Repo {
            name: None,
            repo: "https://git.example.com/acme/monorepo".into(),
            git_url: "git://radicle-ci.radicle.svc.cluster.local/z4B9".into(),
            jobs: vec![],
        };
        Run::new(
            &repo,
            job,
            "rad:z4B9yQAAPALKvH4CQ7DiQbmbZXXqE",
            "4429806ad52f54f2af0b4a2518fc66aaab7f7e72",
            "e15f3d8defb5f1c94f34ae9be7de44b8623a0f06",
            Duration::from_secs(3600),
        )
    }

    #[test]
    fn the_request_fetches_from_the_node_and_starts_from_the_repos_profile() {
        let body = run("check").request(1);
        assert_eq!(body["repo"], "https://git.example.com/acme/monorepo");
        assert_eq!(
            body["git_url"],
            "git://radicle-ci.radicle.svc.cluster.local/z4B9"
        );
        assert_eq!(body["ref"], "e15f3d8defb5f1c94f34ae9be7de44b8623a0f06");
        assert_eq!(body["job"], "quality:build");
        assert_eq!(body["command"], json!(["git", "log", "-1"]));
        assert_eq!(body["run_id"], "ci-z4B9yQ-4429806-e15f3d8-check");
        assert_eq!(body["ttl_secs"], 4200, "longer than the run timeout");
        let body = run_of(&Job {
            ttl_secs: Some(900),
            ..job("check")
        })
        .request(2);
        assert_eq!(body["ttl_secs"], 900);
        assert_eq!(body["run_id"], "ci-z4B9yQ-4429806-e15f3d8-check-a2");
    }

    #[test]
    fn a_run_id_is_a_label_value_of_its_own() {
        let long = "x".repeat(80);
        let names = [
            "lint",
            "lint:",
            "lint-",
            "quality:build",
            "quality-build",
            &format!("{long}a"),
            &format!("{long}b"),
            &"y".repeat(63 - 26),
        ];
        let mut ids: Vec<String> = names
            .iter()
            .flat_map(|name| (1..=ATTEMPTS).map(|n| run(name).id(n)))
            .collect();
        ids.extend(names.iter().flat_map(|name| {
            (1..=ATTEMPTS).map(|n| run(name).again("26ee359eaae498253534").id(n))
        }));
        assert_eq!(
            run("check").again("26ee359eaae498253534").id(2),
            "ci-z4B9yQ-4429806-e15f3d8-check-r26ee359-a2"
        );
        for id in &ids {
            assert!(id.len() <= 63, "{id}");
            assert!(
                id.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
                    && id.ends_with(|c: char| c.is_ascii_alphanumeric()),
                "{id}"
            );
        }
        assert!(ids.iter().filter(|id| id.ends_with("-a2")).count() == 2 * names.len());
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 2 * names.len() * ATTEMPTS as usize);
    }

    /// A sandbox API where each creation takes the next of `plan`: the answers
    /// to its polls, the last one repeated.
    #[derive(Default)]
    struct Cluster {
        plan: Mutex<VecDeque<Vec<(u16, Value)>>>,
        sandboxes: Mutex<HashMap<String, VecDeque<(u16, Value)>>>,
        /// The `run_id` of each creation, in order, and what is listed for one.
        created: Mutex<Vec<String>>,
        listed: Mutex<HashMap<String, Value>>,
    }

    async fn cluster(plan: &[&[(u16, Value)]]) -> (Client, Arc<Cluster>) {
        let cluster = Arc::new(Cluster {
            plan: Mutex::new(plan.iter().map(|polls| polls.to_vec()).collect()),
            ..Default::default()
        });
        async fn list(
            State(cluster): State<Arc<Cluster>>,
            Query(query): Query<HashMap<String, String>>,
        ) -> Json<Value> {
            let listed = cluster.listed.lock().unwrap();
            Json(listed.get(&query["run_id"]).cloned().unwrap_or(json!([])))
        }
        async fn create(
            State(cluster): State<Arc<Cluster>>,
            Json(request): Json<Value>,
        ) -> (StatusCode, Json<Value>) {
            let run = request["run_id"].as_str().unwrap().to_string();
            let polls = cluster.plan.lock().unwrap().pop_front().expect("planned");
            cluster
                .sandboxes
                .lock()
                .unwrap()
                .insert(run.clone(), polls.into());
            cluster.created.lock().unwrap().push(run.clone());
            (StatusCode::CREATED, Json(json!({"id": run})))
        }
        async fn poll(
            State(cluster): State<Arc<Cluster>>,
            Path(id): Path<String>,
        ) -> (StatusCode, Json<Value>) {
            let mut sandboxes = cluster.sandboxes.lock().unwrap();
            let polls = sandboxes.get_mut(&id).expect("created");
            let (status, body) = match polls.len() {
                1 => polls[0].clone(),
                _ => polls.pop_front().unwrap(),
            };
            (StatusCode::from_u16(status).unwrap(), Json(body))
        }
        let app = Router::new()
            .route("/api/sandboxes", get(list).post(create))
            .route("/api/sandboxes/{id}", get(poll))
            .route("/api/sandboxes/{id}/log", get(|| async { "log" }))
            .with_state(cluster.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (crate::sandbox::tests::client(url, 1), cluster)
    }

    async fn end(client: &Client, run: &Run) -> Outcome {
        ended(client, run, &|_| {}).await.outcome
    }

    async fn ended(
        client: &Client,
        run: &Run,
        progress: &(dyn Fn(&Progress) + Send + Sync),
    ) -> Ended {
        let timeouts = Timeouts {
            queue: Duration::from_secs(10),
            run: Duration::from_secs(10),
        };
        client.run_observed(run, timeouts, progress).await
    }

    fn ready() -> (u16, Value) {
        (
            200,
            json!({"state": "ready", "started_at": "2026-12-01T08:00:00Z"}),
        )
    }

    fn passed() -> (u16, Value) {
        (200, json!({"state": "succeeded", "cause": "command"}))
    }

    fn stopping(cause: Option<&str>) -> (u16, Value) {
        (
            200,
            json!({"state": "stopping", "cause": cause, "started_at": "2026-12-01T08:00:00Z"}),
        )
    }

    fn failed(cause: &str) -> (u16, Value) {
        (
            200,
            json!({"state": "failed", "cause": cause, "exit_code": 137, "started_at": "2026-12-01T08:00:00Z"}),
        )
    }

    fn gone() -> (u16, Value) {
        (404, Value::Null)
    }

    const FIRST: &str = "ci-z4B9yQ-4429806-e15f3d8-check";

    #[tokio::test]
    async fn an_interrupted_run_starts_again_and_ends_as_its_command_does() {
        for interrupted in [
            vec![ready(), stopping(Some("evicted")), gone()],
            vec![ready(), stopping(Some("node_lost")), gone()],
            vec![ready(), failed("evicted")],
            vec![ready(), gone()],
            vec![ready(), stopping(None), gone()],
            vec![gone()],
        ] {
            let (client, cluster) = cluster(&[&interrupted, &[ready(), passed()]]).await;
            assert_eq!(end(&client, &run("check")).await, Outcome::Passed);
            assert_eq!(
                *cluster.created.lock().unwrap(),
                [FIRST.to_string(), format!("{FIRST}-a2")],
                "{interrupted:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_run_interrupted_three_times_ends_saying_so() {
        let evicted = [ready(), stopping(Some("evicted")), gone()];
        let (client, cluster) = cluster(&[&evicted, &evicted, &evicted]).await;
        let outcome = end(&client, &run("check")).await;
        assert_eq!(outcome, Outcome::Interrupted);
        assert_eq!(cluster.created.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_run_says_its_attempts_as_they_go_and_when_it_ends() {
        let mut evicted = stopping(Some("evicted"));
        evicted.1["node"] = json!("node-1");
        let (client, _) = cluster(&[&[ready(), evicted, gone()], &[ready(), passed()]]).await;
        let seen = Mutex::new(Vec::new());
        let ended = ended(&client, &run("check"), &|progress| {
            seen.lock().unwrap().push((
                progress.state.to_string(),
                progress.reason.map(String::from),
                progress.attempt,
            ))
        })
        .await;
        assert_eq!(ended.attempt, 2);
        assert_eq!(
            ended.interrupted[0].interruption.node.as_deref(),
            Some("node-1")
        );
        let seen = seen.lock().unwrap();
        let states: Vec<_> = seen.iter().map(|(s, _, n)| (s.as_str(), *n)).collect();
        assert_eq!(
            states,
            [
                ("ready", 1),
                ("stopping", 1),
                ("retrying", 2),
                ("ready", 2),
                ("succeeded", 2)
            ]
        );
        assert_eq!(seen[2].1.as_deref(), Some("evicted from `node-1`"));
    }

    #[test]
    fn the_detail_says_what_the_attempts_were() {
        let cut = |cause: &str, node: Option<&str>| Interrupted {
            interruption: Interruption {
                cause: cause.into(),
                started: true,
                node: node.map(String::from),
            },
            lasted: Duration::from_secs(187),
        };
        let failed = |exit_code, reason: Option<&str>| Outcome::Failed {
            exit_code,
            reason: reason.map(String::from),
            log_tail: String::new(),
        };
        let detail = |outcome, attempt, interrupted: &[Interrupted]| {
            Ended {
                outcome,
                attempt,
                interrupted: interrupted.to_vec(),
            }
            .detail()
        };
        let evicted = cut("evicted", Some("node-1"));
        let lost = cut("lost", None);
        assert_eq!(detail(Outcome::Passed, 1, &[]), "");
        assert_eq!(
            detail(Outcome::Passed, 2, std::slice::from_ref(&evicted)),
            "passed on the second attempt: evicted from `node-1` after 3m07s"
        );
        assert_eq!(
            detail(Outcome::Passed, 2, &[]),
            "passed on the second attempt",
            "after a restart"
        );
        assert_eq!(detail(failed(Some(3), None), 1, &[]), "exit 3");
        assert_eq!(detail(failed(None, Some("OOMKilled")), 1, &[]), "OOMKilled");
        assert_eq!(detail(failed(None, None), 1, &[]), "failed");
        assert_eq!(
            detail(failed(Some(3), None), 3, &[evicted.clone(), lost.clone()]),
            "exit 3, on the third attempt: evicted from `node-1` after 3m07s; gone after 3m07s"
        );
        assert_eq!(
            detail(
                Outcome::Error("waited 9 s for a node".into()),
                2,
                std::slice::from_ref(&lost)
            ),
            "waited 9 s for a node, on the second attempt: gone after 3m07s"
        );
        assert_eq!(
            detail(Outcome::Interrupted, 1, std::slice::from_ref(&evicted)),
            "interrupted: evicted from `node-1` after 3m07s, not retried"
        );
        assert_eq!(
            detail(
                Outcome::Interrupted,
                3,
                &[evicted, lost, cut("node_lost", Some("node-2"))]
            ),
            "3 attempts interrupted: evicted from `node-1` after 3m07s; gone after 3m07s; lost with its node, gone from `node-2` after 3m07s"
        );
    }

    #[tokio::test]
    async fn a_run_nothing_interrupted_never_starts_again() {
        for ended in [
            vec![ready(), failed("command")],
            vec![ready(), failed("oom")],
            vec![ready(), failed("deadline")],
            vec![failed("start_error")],
            vec![ready(), stopping(Some("cancelled")), gone()],
            vec![ready(), (200, json!({"state": "failed", "exit_code": 3}))],
        ] {
            let (client, cluster) = cluster(&[&ended]).await;
            let outcome = end(&client, &run("check")).await;
            assert_ne!(outcome, Outcome::Passed, "{ended:?}");
            assert_eq!(cluster.created.lock().unwrap().len(), 1, "{ended:?}");
        }
    }

    #[tokio::test]
    async fn a_pod_stuck_terminating_is_not_waited_for() {
        let stuck = [ready(), stopping(Some("node_lost"))];
        let (client, cluster) = cluster(&[&stuck, &[passed()]]).await;
        assert_eq!(end(&client, &run("check")).await, Outcome::Passed);
        assert_eq!(cluster.created.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_restarted_broker_follows_the_latest_attempt() {
        for state in ["ready", "stopping"] {
            let (client, cluster) = cluster(&[]).await;
            let second = format!("{FIRST}-a2");
            cluster.listed.lock().unwrap().extend([
                (
                    FIRST.to_string(),
                    json!([{"id": FIRST, "state": "failed", "cause": "evicted"}]),
                ),
                (second.clone(), json!([{"id": second, "state": state}])),
            ]);
            cluster
                .sandboxes
                .lock()
                .unwrap()
                .insert(second, [passed()].into());
            assert_eq!(end(&client, &run("check")).await, Outcome::Passed);
            assert!(cluster.created.lock().unwrap().is_empty(), "{state}");
        }
    }

    #[tokio::test]
    async fn a_restarted_broker_starts_the_attempt_after_the_interrupted_one() {
        let (client, cluster) = cluster(&[&[passed()]]).await;
        cluster
            .listed
            .lock()
            .unwrap()
            .insert(FIRST.to_string(), json!([{"id": FIRST, "state": "failed"}]));
        cluster
            .sandboxes
            .lock()
            .unwrap()
            .insert(FIRST.to_string(), [failed("evicted")].into());
        assert_eq!(end(&client, &run("check")).await, Outcome::Passed);
        assert_eq!(*cluster.created.lock().unwrap(), [format!("{FIRST}-a2")]);
    }

    #[tokio::test]
    async fn a_job_says_which_interrupted_runs_start_again() {
        let unstarted = |cause| {
            vec![
                (200, json!({"state": "pending", "started_at": null})),
                (
                    200,
                    json!({"state": "stopping", "cause": cause, "started_at": null}),
                ),
                gone(),
            ]
        };
        let old_server = vec![(200, json!({"state": "failed", "cause": "evicted"}))];
        let ran = vec![ready(), stopping(Some("evicted")), gone()];
        for (retry, interrupted, starts) in [
            (Retry::Infra, ran.clone(), 2),
            (Retry::BeforeStart, ran.clone(), 1),
            (Retry::BeforeStart, unstarted("evicted"), 2),
            (Retry::BeforeStart, vec![ready(), gone()], 1),
            (
                Retry::BeforeStart,
                vec![
                    (200, json!({"state": "pending", "started_at": null})),
                    gone(),
                ],
                1,
            ),
            (Retry::BeforeStart, old_server, 1),
            (Retry::Never, ran, 1),
            (Retry::Never, unstarted("evicted"), 1),
        ] {
            let (client, cluster) = cluster(&[&interrupted, &[passed()]]).await;
            end(
                &client,
                &run_of(&Job {
                    retry,
                    ..job("check")
                }),
            )
            .await;
            assert_eq!(
                cluster.created.lock().unwrap().len(),
                starts,
                "{retry:?} {interrupted:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_wait_between_attempts_leaves_the_brokers_run_free() {
        let evicted = [ready(), stopping(Some("evicted")), gone()];
        let (mut client, cluster) = cluster(&[&evicted, &[passed()], &[passed()]]).await;
        client.attempt_waits = [Duration::from_millis(400); 2];
        let (check, other) = (run("check"), run("other"));
        let late = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            end(&client, &other).await
        };
        let (a, b) = tokio::join!(end(&client, &check), late);
        assert_eq!((a, b), (Outcome::Passed, Outcome::Passed));
        assert_eq!(
            *cluster.created.lock().unwrap(),
            [
                FIRST,
                &FIRST.replace("check", "other"),
                &format!("{FIRST}-a2")
            ]
        );
    }
}
