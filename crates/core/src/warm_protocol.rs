//! What the leader and the producers of warm images tell each other.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::types::DigestInfo;

/// The version of the manifests `ferris-runner image push` records.
pub const IMAGE_MANIFEST_VERSION: u32 = 1;

/// The one output of the `ActionResult` an image's manifest is recorded as.
pub const IMAGE_MANIFEST_PATH: &str = "manifest.json";

/// The Action Cache key an image's manifest is recorded under, in the shared
/// tenant: where `ferris-runner image push` writes it and the leader reads it.
pub fn image_key(name: &str) -> DigestInfo {
    DigestInfo::from_bytes(format!("ferrisrbe-image/v{IMAGE_MANIFEST_VERSION}\0{name}").as_bytes())
}

/// `POST /api/warm-leases`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct LeaseRequest {
    /// Unique among the caller's producers, e.g. the pod name.
    pub producer: String,
    /// The profile the producer holds, so it keeps it.
    #[serde(default)]
    pub current: Option<String>,
    /// Repositories it may clone; empty takes any.
    #[serde(default)]
    pub repos: Vec<String>,
    /// Its volume: a profile qualifies when its workspace and output base
    /// lie under it. Empty takes any.
    #[serde(default)]
    pub cache_dir: String,
    /// The newest image of `current`.
    #[serde(default)]
    pub published: Option<Published>,
    /// The profile this producer was launched for: it gets it whenever it
    /// is eligible and nobody else holds it, whatever its rank.
    #[serde(default)]
    pub want: Option<String>,
}

/// An image of a warmed profile, as `ferris-runner image push` named it.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Published {
    pub image: String,
    pub commit: String,
    pub generation: String,
    /// What the round that pushed it cost, for the leader's metrics; absent
    /// from a producer that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<RoundReport>,
}

/// The cost of one producer round, as the producer reports it with the image.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct RoundReport {
    /// Chunks the image holds.
    pub chunks: u64,
    /// Chunks the round uploaded: the ones it changed, or every one of a cold round.
    pub uploaded_chunks: u64,
    pub uploaded_bytes: u64,
    /// Fetch and replay.
    pub warm_secs: f64,
    /// Dump, trim and push.
    pub publish_secs: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseAnswer {
    /// `None` when every profile it may warm is held by another producer.
    pub profile: Option<WarmProfile>,
    pub expires_in_secs: u64,
    /// The newest image the leader serves for the profile, announced or
    /// restored: what a stateless round starts from. The `warm/<profile>/latest`
    /// alias in the Action Cache is written by whichever replica took the push
    /// and read from whichever answers, and a replica whose disk kept an older
    /// copy made every round warm cold (2026-11-06).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<Published>,
}

/// `GET /api/warm-images`: the image that serves a job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WarmImage {
    #[serde(flatten)]
    pub published: Published,
    pub published_at: DateTime<Utc>,
    pub profile: WarmProfile,
    /// The share of the job's builds this profile served.
    pub share: f64,
    /// No profile serves the job: this is the repository's newest image,
    /// good for its files (checkout, external repos) but not its servers.
    #[serde(default)]
    pub fallback: bool,
}

/// One Bazel server worth keeping warm, with what a producer replays to warm
/// it: `bazel <startup_options> <command> <args>` in `workspace`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct WarmProfile {
    /// Stable across windows while the profile does not change.
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tenant: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repo_url: String,
    pub workspace: String,
    /// `--binary_path` of the client: another binary starts another server.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bazel: String,
    pub startup_options: Vec<String>,
    pub command: String,
    /// The explicit options of the newest sampled build and its Starlark
    /// build settings, without the unshaping ones, then `--` and its target
    /// patterns. A replay without the Starlark settings configures another
    /// build: `--config=ci` reaches it expanded into native options only.
    pub args: Vec<String>,
    /// Every shaping option, rc files and Starlark settings included: what
    /// makes the profile.
    pub options: Vec<String>,
    /// The `--remote_download_outputs` mode of the profile's builds, the one
    /// that downloads most when they differ. Left out of `options` because it
    /// does not shape analysis, but replayed: it decides which outputs the
    /// image holds, and a job that runs a tool it built (`aspect format` builds
    /// its formatter with `toplevel`) fails on an image without it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub download_outputs: String,
    /// The `--remote_download_regex` values of the profile's builds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub download_regex: Vec<String>,
    /// The `REPLAYED_OPTIONS` of the profile's builds in command-line
    /// order, rc files included: out of `options` and of the id, passed by the
    /// replay after them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replayed: Vec<String>,
    /// Estimated builds of the window served by this profile.
    pub builds: u64,
    /// Estimated builds per job.
    pub jobs: BTreeMap<String, u64>,
    /// The newest producer build in the window that replayed this profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmed: Option<Warmed>,
}

/// A producer's replay of a profile, as the BES recorded it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Warmed {
    pub invocation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    /// Whether the replay falls in the profile it claims: when it does not,
    /// the jobs' clients would not take the server it warmed.
    pub replays: bool,
}
