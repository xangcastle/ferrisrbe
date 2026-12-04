//! Settings, from the environment, and the jobs file.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

use crate::run::Retry;
use crate::sandbox::Timeouts;

/// A repository the broker runs CI for, keyed by its RID in the jobs file.
#[derive(Debug, Clone, Deserialize)]
pub struct Repo {
    /// The name the Mattermost post shows; the RID when unset.
    #[serde(default)]
    pub name: Option<String>,
    /// The repository as CI names it (`CI_PROJECT_URL`): picks the warm
    /// profile the runs start from.
    pub repo: String,
    /// Where the runs fetch the revision from: the node's git-daemon.
    pub git_url: String,
    pub jobs: Vec<Job>,
}

/// One run per revision: a sandbox of the CI job `job` that execs `command`.
#[derive(Debug, Clone, Deserialize)]
pub struct Job {
    /// The name the report shows.
    pub name: String,
    /// The CI job whose warm image the run starts from (`quality:build`).
    pub job: String,
    pub command: Vec<String>,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
    /// Which runs that the cluster interrupts start again.
    #[serde(default)]
    pub retry: Retry,
}

/// Where the Mattermost posts go: the bot and the CI channel.
#[derive(Debug, Clone)]
pub struct MattermostSettings {
    /// `<server>/api/v4`.
    pub base: String,
    pub token: String,
    pub channel: String,
}

/// Keycloak client credentials for the sandbox API.
#[derive(Debug, Clone)]
pub struct Credentials {
    pub token_url: String,
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Debug)]
pub struct Config {
    /// The node's control socket.
    pub socket: PathBuf,
    /// The `rad` executable, run with the node's `RAD_HOME`.
    pub rad: PathBuf,
    /// FerrisRBE's HTTP API.
    pub api: String,
    /// `None` where the API has no auth (the local stack).
    pub credentials: Option<Credentials>,
    pub repos: HashMap<String, Repo>,
    /// How long a run may wait and run before the broker deletes it.
    pub timeouts: Timeouts,
    /// How many runs the broker keeps at once: FerrisRBE's sandbox quota
    /// (`RBE_SANDBOX_MAX`) is shared with the coder agents.
    pub max_runs: usize,
    /// `None` without `MATTERMOST_API_BASE`, `MATTERMOST_BOT_TOKEN` and
    /// `MATTERMOST_CI_CHANNEL_ID`: no posts, only the patch comment.
    pub mattermost: Option<MattermostSettings>,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let var = |key: &str| std::env::var(key).ok().filter(|v| !v.is_empty());
        let required = |key: &str| var(key).ok_or_else(|| anyhow::anyhow!("{key} is not set"));
        let seconds = |key: &str| -> anyhow::Result<Duration> {
            let given = var(key).map(|v| v.parse()).transpose()?;
            Ok(Duration::from_secs(given.unwrap_or(3600)))
        };
        let jobs = PathBuf::from(required("FERRIS_CI_JOBS")?);
        let credentials = match var("FERRIS_CI_TOKEN_URL") {
            Some(token_url) => Some(Credentials {
                token_url,
                client_id: required("FERRIS_CI_CLIENT_ID")?,
                client_secret: required("FERRIS_CI_CLIENT_SECRET")?,
            }),
            None => None,
        };
        Ok(Self {
            socket: PathBuf::from(
                var("FERRIS_CI_SOCKET")
                    .unwrap_or_else(|| "/root/.radicle/node/control.sock".into()),
            ),
            rad: PathBuf::from(var("FERRIS_CI_RAD").unwrap_or_else(|| "rad".into())),
            api: required("FERRIS_API_URL")?
                .trim_end_matches('/')
                .to_string(),
            credentials,
            repos: parse_jobs(&std::fs::read(&jobs)?)?,
            timeouts: Timeouts {
                queue: seconds("FERRIS_CI_QUEUE_TIMEOUT_SECS")?,
                run: seconds("FERRIS_CI_RUN_TIMEOUT_SECS")?,
            },
            max_runs: var("FERRIS_CI_MAX_RUNS")
                .map(|v| v.parse())
                .transpose()?
                .unwrap_or(2)
                .max(1),
            mattermost: match (
                var("MATTERMOST_API_BASE"),
                var("MATTERMOST_BOT_TOKEN"),
                var("MATTERMOST_CI_CHANNEL_ID"),
            ) {
                (Some(base), Some(token), Some(channel)) => Some(MattermostSettings {
                    base: api_base(&base),
                    token,
                    channel,
                }),
                _ => None,
            },
        })
    }
}

/// A Mattermost server URL or API base, as `<server>/api/v4`.
pub fn api_base(url: &str) -> String {
    let base = url.trim_end_matches('/');
    if base.ends_with("/api/v4") {
        base.to_string()
    } else {
        format!("{base}/api/v4")
    }
}

/// The jobs file: `{"<rid>": {"repo", "git_url", "jobs": [...]}}`.
pub fn parse_jobs(bytes: &[u8]) -> anyhow::Result<HashMap<String, Repo>> {
    let repos: HashMap<String, Repo> = serde_json::from_slice(bytes)?;
    for (rid, repo) in &repos {
        anyhow::ensure!(rid.starts_with("rad:"), "{rid} is not a RID");
        anyhow::ensure!(!repo.jobs.is_empty(), "{rid} has no jobs");
        for job in &repo.jobs {
            anyhow::ensure!(!job.command.is_empty(), "{rid} {}: empty command", job.name);
        }
    }
    Ok(repos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mattermost_url_becomes_its_api_base() {
        assert_eq!(
            api_base("https://chat.example/"),
            "https://chat.example/api/v4"
        );
        assert_eq!(
            api_base("https://chat.example/api/v4"),
            "https://chat.example/api/v4"
        );
    }

    #[test]
    fn the_jobs_file_names_each_repository_by_its_rid() {
        let repos = parse_jobs(
            br#"{"rad:z4B9yQAAPALKvH4CQ7DiQbmbZXXqE": {
                "repo": "https://git.example.com/acme/monorepo",
                "git_url": "git://radicle-ci.radicle.svc.cluster.local/z4B9yQAAPALKvH4CQ7DiQbmbZXXqE",
                "jobs": [{"name": "check", "job": "quality:build", "command": ["git", "log", "-1"]}]
            }}"#,
        )
        .unwrap();
        let repo = &repos["rad:z4B9yQAAPALKvH4CQ7DiQbmbZXXqE"];
        assert_eq!(repo.jobs[0].job, "quality:build");
        assert_eq!(repo.jobs[0].ttl_secs, None);
        assert!(parse_jobs(br#"{"z4B9": {"repo": "r", "git_url": "g", "jobs": [{"name": "a", "job": "b", "command": ["c"]}]}}"#).is_err());
        assert!(parse_jobs(br#"{"rad:z4B9": {"repo": "r", "git_url": "g", "jobs": []}}"#).is_err());
        assert!(parse_jobs(br#"{"rad:z4B9": {"repo": "r", "git_url": "g", "jobs": [{"name": "a", "job": "b", "command": []}]}}"#).is_err());
    }
}
