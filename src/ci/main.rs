//! `ferris-ci`: CI for the patches a Radicle node replicates.
//!
//! It runs beside the CI node (`.k8s/radicle/ci-statefulset.yaml`) and
//! subscribes to the node's events on its control socket. When the node
//! fetches a new revision of a patch of a configured repository, it runs each
//! of the repository's jobs as a FerrisRBE sandbox run on the revision's head,
//! fetched from the node's git-daemon, waits for them and comments the outcome
//! on that revision with the node's identity (`rad patch comment`).
//!
//! Jobs come from the JSON file `FERRIS_CI_JOBS` ([`config::Repo`]).
//!
//! Every time it subscribes, at start and when the node restarts, it also
//! goes through the open patches of each repository: a revision fetched
//! while it was down, or whose runs it was waiting for when it stopped, gets
//! its report then, every patch at once, as the sandbox client already caps
//! the runs in flight. A run it had started is followed, not started again
//! ([`run`]), and a revision that already has its report
//! is left alone ([`patch::reported`]).
//!
//! A delegate's `/retry` on the revision under CI runs its jobs again
//! ([`retry`]).
//!
//! With the `MATTERMOST_*` settings it also keeps a post
//! per patch in the CI channel, edited live as each run moves
//! ([`mattermost::Post`]).

mod board;
mod config;
mod events;
mod mattermost;
mod patch;
mod retry;
mod run;
mod sandbox;
mod seen;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tracing::{error, info, warn};

use board::Board;
use config::{Config, Job};
use mattermost::{Mattermost, Post};
use run::{Ended, Run};
use sandbox::{Client, Outcome};
use seen::Seen;

/// What every check shares: settings, the sandbox client, the revision heads
/// this process took on (given back when their comment fails, so the next
/// check of the patch comments them), this node's Node ID and the Mattermost
/// client.
struct Broker {
    config: Config,
    client: Client,
    seen: Mutex<Seen>,
    node: Option<String>,
    mattermost: Option<Arc<Mattermost>>,
    /// The heads whose jobs are running again, as `<rid>/<head>`.
    retrying: Mutex<HashSet<String>>,
}

/// The only retry of a head at a time, while it lives.
struct Retrying<'a> {
    heads: &'a Mutex<HashSet<String>>,
    head: String,
}

impl<'a> Retrying<'a> {
    /// `None` when `head` has one already.
    fn start(heads: &'a Mutex<HashSet<String>>, head: String) -> Option<Self> {
        let free = heads.lock().expect("retrying lock").insert(head.clone());
        free.then_some(Self { heads, head })
    }
}

impl Drop for Retrying<'_> {
    fn drop(&mut self) {
        self.heads.lock().expect("retrying lock").remove(&self.head);
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let config = Config::from_env()?;
    let client = Client::new(&config)?;
    let node = node_id(&config).await;
    let mattermost = config
        .mattermost
        .clone()
        .map(Mattermost::new)
        .transpose()?
        .map(Arc::new);
    info!(
        "ferris-ci: {} repositories, events from {}, Mattermost {}",
        config.repos.len(),
        config.socket.display(),
        if mattermost.is_some() { "on" } else { "off" }
    );
    let broker = Arc::new(Broker {
        config,
        client,
        seen: Mutex::new(Seen::new(seen::CAPACITY)),
        node,
        mattermost,
        retrying: Mutex::default(),
    });
    loop {
        let mut lines = match events::subscribe(&broker.config.socket).await {
            Ok(lines) => lines,
            Err(e) => {
                warn!("subscribing to {}: {e:#}", broker.config.socket.display());
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        for rid in broker.config.repos.keys() {
            let (broker, rid) = (broker.clone(), rid.clone());
            tokio::spawn(async move {
                let patches = match patch::list(&broker.config.rad, &rid).await {
                    Ok(patches) => patches,
                    Err(e) => return error!("{rid}: listing patches: {e:#}"),
                };
                for patch in patches {
                    let (broker, rid) = (broker.clone(), rid.clone());
                    tokio::spawn(async move {
                        if let Err(e) = broker.check(&rid, &patch).await {
                            error!("{rid} patch {patch}: {e:#}");
                        }
                    });
                }
            });
        }
        while let Ok(Some(line)) = lines.next_line().await {
            for (rid, patch) in events::fetched_patches(&line) {
                if !broker.config.repos.contains_key(&rid) {
                    continue;
                }
                let broker = broker.clone();
                tokio::spawn(async move {
                    if let Err(e) = broker.check(&rid, &patch).await {
                        error!("{rid} patch {patch}: {e:#}");
                    }
                });
            }
        }
        warn!("the node closed its event stream, subscribing again");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// This node's Node ID, or `None` when `rad` cannot say; without it every
/// open revision looks unreported, so a restart may comment one again.
async fn node_id(config: &Config) -> Option<String> {
    match patch::node_id(&config.rad).await {
        Ok(nid) => Some(nid),
        Err(e) => {
            warn!("{e:#}");
            None
        }
    }
}

impl Broker {
    /// Runs the jobs of `rid` on the newest revision of `patch`, once per
    /// revision head, and comments their outcome on it, unless it is
    /// already there; then the `/retry` comments on it. The patch's
    /// Mattermost post follows the runs live.
    async fn check(&self, rid: &str, patch: &str) -> anyhow::Result<()> {
        let config = &self.config;
        let repo = &config.repos[rid];
        let shown = patch::show(&config.rad, rid, patch).await?;
        let Some(revision) = patch::revision_to_check(&shown) else {
            return Ok(());
        };
        let key = format!("{rid}/{}/{}", revision.id, revision.head);
        let reported = self
            .node
            .as_deref()
            .is_some_and(|node| patch::reported(&shown, &revision, node));
        if reported || !self.seen.lock().expect("seen lock").take(&key) {
            return self.retries(rid, patch, &shown, &revision, reported).await;
        }
        let jobs: Vec<&Job> = repo.jobs.iter().collect();
        let header = patch::report_header(&revision.head);
        let commented = self
            .run(rid, patch, &shown, &revision, &jobs, &header, None)
            .await;
        if commented.is_err() {
            self.seen.lock().expect("seen lock").release(&key);
        }
        commented
    }

    /// Runs `jobs` on `revision` and comments their outcome under `header`;
    /// `retry` is the comment that asked for them again.
    #[allow(clippy::too_many_arguments)]
    async fn run(
        &self,
        rid: &str,
        patch: &str,
        shown: &serde_json::Value,
        revision: &patch::Revision,
        jobs: &[&Job],
        header: &str,
        retry: Option<&str>,
    ) -> anyhow::Result<()> {
        let config = &self.config;
        let repo = &config.repos[rid];
        info!(
            "{rid} patch {patch}: revision {} at {}{}",
            revision.id,
            revision.head,
            retry.map_or(String::new(), |id| format!(", asked again by {id}"))
        );
        let post = self.open_post(rid, patch, shown, revision, jobs).await;
        let runs = jobs.iter().map(|job| {
            let mut request = Run::new(repo, job, rid, patch, &revision.head, config.timeouts.run);
            if let Some(id) = retry {
                request = request.again(id);
            }
            let post = post.as_ref();
            async move {
                let ended = self
                    .client
                    .run_observed(&request, config.timeouts, &|progress| {
                        if let Some(post) = post {
                            post.progress(&job.name, progress);
                        }
                    })
                    .await;
                (*job, ended)
            }
        });
        let outcomes = futures::future::join_all(runs).await;
        for (job, ended) in &outcomes {
            match &ended.outcome {
                Outcome::Passed => info!("{rid} {}: {} passed", revision.head, job.name),
                other => warn!("{rid} {}: {} {other:?}", revision.head, job.name),
            }
        }
        let message = patch::report_under(header, &outcomes);
        let commented = patch::comment(&config.rad, rid, &revision.id, &message).await;
        if let Some(post) = post {
            let ended: Vec<(String, String, Ended)> = outcomes
                .iter()
                .map(|(job, ended)| (job.name.clone(), job.job.clone(), ended.clone()))
                .collect();
            post.finish(&revision.head, &ended).await;
        }
        commented
    }

    /// Answers the `/retry` comments of `revision`'s delegates, each once:
    /// with the report of the jobs it starts, or with why it starts none.
    /// `reported` is whether the revision has its initial report.
    async fn retries(
        &self,
        rid: &str,
        patch: &str,
        shown: &serde_json::Value,
        revision: &patch::Revision,
        reported: bool,
    ) -> anyhow::Result<()> {
        let Some(node) = self.node.as_deref() else {
            return Ok(());
        };
        let discussion = &shown["revisions"][&revision.id]["discussion"];
        let requests = retry::requests(discussion, node);
        if requests.is_empty() {
            return Ok(());
        }
        let delegates = patch::delegates(&self.config.rad, rid).await?;
        let (allowed, others) = retry::of_delegates(requests, &delegates);
        for request in others {
            info!(
                "{rid} patch {patch}: {} of {}, not a delegate: left alone",
                request.id, request.author
            );
        }
        let answers = allowed.iter().map(|request| async move {
            let key = format!("{rid}/{}/{}", revision.id, request.id);
            if !self.seen.lock().expect("seen lock").take(&key) {
                return Ok(());
            }
            let answered = self
                .answer(rid, patch, shown, revision, reported, node, request)
                .await;
            if answered.is_err() {
                self.seen.lock().expect("seen lock").release(&key);
            }
            answered
        });
        futures::future::join_all(answers)
            .await
            .into_iter()
            .collect::<anyhow::Result<()>>()
    }

    #[allow(clippy::too_many_arguments)]
    async fn answer(
        &self,
        rid: &str,
        patch: &str,
        shown: &serde_json::Value,
        revision: &patch::Revision,
        reported: bool,
        node: &str,
        request: &retry::Request,
    ) -> anyhow::Result<()> {
        let config = &self.config;
        let repo = &config.repos[rid];
        let discussion = &shown["revisions"][&revision.id]["discussion"];
        let header = retry::header(&request.id, &revision.head);
        let retrying = Retrying::start(&self.retrying, format!("{rid}/{}", revision.head));
        let not_passed = retry::not_passed(discussion, &revision.head, node, &repo.jobs);
        match retry::jobs_for(
            request,
            reported,
            retrying.is_none(),
            &repo.jobs,
            not_passed,
        ) {
            Ok(jobs) => {
                self.run(
                    rid,
                    patch,
                    shown,
                    revision,
                    &jobs,
                    &header,
                    Some(&request.id),
                )
                .await
            }
            Err(why) => {
                drop(retrying);
                let message = format!("{header}\n\nNot started: {why}");
                patch::comment(&config.rad, rid, &revision.id, &message).await
            }
        }
    }

    /// The patch's Mattermost post with `jobs` of this revision queued, or
    /// `None` without Mattermost or when the post cannot be made: the runs
    /// and the patch comment go on regardless.
    async fn open_post(
        &self,
        rid: &str,
        patch: &str,
        shown: &serde_json::Value,
        revision: &patch::Revision,
        jobs: &[&Job],
    ) -> Option<Post> {
        let mattermost = self.mattermost.clone()?;
        let repo = &self.config.repos[rid];
        let board = Board {
            group: board::group(rid, patch),
            rid: rid.to_string(),
            repo: repo.name.clone().unwrap_or_else(|| rid.to_string()),
            patch: patch.to_string(),
            title: shown["title"].as_str().unwrap_or_default().to_string(),
            author: shown["author"]["id"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            ..Default::default()
        };
        let jobs: Vec<(String, String)> = jobs
            .iter()
            .map(|job| (job.name.clone(), job.job.clone()))
            .collect();
        match Post::open(mattermost, board, &revision.id, &revision.head, &jobs).await {
            Ok(post) => Some(post),
            Err(e) => {
                warn!("{rid} patch {patch}: Mattermost post: {e:#}");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_head_has_one_retry_at_a_time() {
        let heads = Mutex::default();
        let first = Retrying::start(&heads, "rid/head".into());
        assert!(first.is_some());
        assert!(Retrying::start(&heads, "rid/head".into()).is_none());
        assert!(Retrying::start(&heads, "rid/other".into()).is_some());
        drop(first);
        assert!(Retrying::start(&heads, "rid/head".into()).is_some());
    }
}
