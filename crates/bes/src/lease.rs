//! Leases of warm profiles to producers, and the images they publish.
//!
//! A producer asks for a profile and renews the lease every few minutes,
//! naming the profile it holds and its newest image. It keeps that profile
//! while the profile ranks within as many places as there are live
//! producers, so a reordering among the warmed profiles moves nobody and no
//! producer throws away a warm volume for nothing; otherwise it gets the
//! best ranked profile nobody holds. A job asks which published image serves
//! it.
//!
//! Leases live in the memory of the leader, which serves the HTTP API. A
//! leader with no live lease, just elected or after every producer stopped,
//! lets each producer keep what it names for one lease period, as it cannot
//! yet tell how many there are; their renewals republish their images.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{DateTime, Utc};
use parking_lot::Mutex;

use crate::models::BuildListItem;
use crate::storage::BesStorage;
use crate::warm::{warm_profiles, WarmProfile, WarmProfiles, WarmQuery};
pub use rbe_core::warm_protocol::{
    image_key, LeaseAnswer, LeaseRequest, Published, RoundReport, WarmImage, IMAGE_MANIFEST_PATH,
    IMAGE_MANIFEST_VERSION,
};
use rbe_metrics::Metrics;

/// A producer that has not renewed for this long no longer holds its profile.
pub const LEASE_TTL: Duration = Duration::from_secs(15 * 60);

/// The leader classifies jobs and plans producers over the builds of this
/// many hours: a long weekend without builds must not drop a job's profile,
/// or its next build starts cold in a profile no producer warms yet.
const PROFILES_WINDOW_HOURS: u64 = 96;

/// A published image serves jobs for this long without a newer one, as long
/// as the window that still finds its profile.
const PUBLISHED_TTL: Duration = Duration::from_secs(PROFILES_WINDOW_HOURS * 60 * 60);

/// The profiles are recomputed from the builds at most this often.
const PROFILES_TTL: Duration = Duration::from_secs(5 * 60);

struct Lease {
    profile: String,
    expires: Instant,
}

struct PublishedAt {
    published: Published,
    at: DateTime<Utc>,
    expires: Instant,
}

struct State {
    leases: HashMap<String, Lease>,
    published: HashMap<String, PublishedAt>,
    profiles: Option<(Instant, Arc<WarmProfiles>)>,
    recovering_until: Instant,
}

/// The leases and published images of one server.
pub struct WarmLeases {
    state: Mutex<State>,
    metrics: Option<Arc<Metrics>>,
    restoring: AtomicBool,
}

impl Default for WarmLeases {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                leases: HashMap::new(),
                published: HashMap::new(),
                profiles: None,
                recovering_until: Instant::now(),
            }),
            metrics: None,
            restoring: AtomicBool::new(false),
        }
    }
}

impl WarmLeases {
    /// Reports the published images and the producer rounds to `metrics`.
    pub fn with_metrics(mut self, metrics: Arc<Metrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Starts no new round until [`Self::restored`]: a new leader serves no
    /// image until it restores the published ones, and a round leased then
    /// falls back to `warm/<profile>/latest` in the Action Cache, where a
    /// replica may hold an older generation whose chunks were collected.
    pub fn await_restore(&self) {
        self.restoring.store(true, Ordering::Release);
    }

    /// Lets new rounds start once the published images were restored, or
    /// their restore was tried.
    pub fn restored(&self) {
        self.restoring.store(false, Ordering::Release);
    }

    /// Reports the state the planner left each warm profile in.
    pub fn report_planner(&self, states: &[(String, &str)]) {
        if let Some(metrics) = &self.metrics {
            metrics.record_warm_planner(states);
        }
    }

    /// Counts a producer job launched for `profile`.
    pub fn report_launch(&self, profile: &str) {
        if let Some(metrics) = &self.metrics {
            metrics.record_warm_producer_launch(profile);
        }
    }
}

/// Whether a producer of `repos` with its volume at `cache_dir` can warm
/// `profile`.
pub fn fits(profile: &WarmProfile, repos: &[String], cache_dir: &str) -> bool {
    if !repos.is_empty() && !repos.contains(&profile.repo_url) {
        return false;
    }
    if cache_dir.is_empty() {
        return true;
    }
    let under = format!("{}/", cache_dir.trim_end_matches('/'));
    profile.workspace.starts_with(&under)
        && profile.startup_options.iter().any(|option| {
            option
                .strip_prefix("--output_base=")
                .is_some_and(|base| base.starts_with(&under))
        })
}

/// The profile for a producer among `eligible`, most used first: `current`
/// while it ranks within the `producers` first and nobody else holds it,
/// else the best ranked one nobody holds.
pub fn assign<'a>(
    eligible: &'a [WarmProfile],
    held: &HashSet<String>,
    current: Option<&str>,
    producers: usize,
) -> Option<&'a WarmProfile> {
    let keeps = eligible
        .iter()
        .take(producers)
        .find(|p| Some(p.id.as_str()) == current && !held.contains(&p.id));
    keeps.or_else(|| eligible.iter().find(|p| !held.contains(&p.id)))
}

/// The newest commit of `branch` in each repository, from `builds` listed
/// newest first: the `COMMIT_SHA` of the first build per `REPO_URL` whose
/// `BRANCH_NAME` is `branch`. A producer's replay is left out, as it carries
/// the metadata of the job it repeats.
pub fn branch_heads(builds: &[BuildListItem], branch: &str) -> HashMap<String, String> {
    let mut heads = HashMap::new();
    for build in builds {
        let field = |key: &str| build.metadata.get(key).filter(|v| !v.is_empty());
        if build.metadata.contains_key("FERRIS_PROFILE")
            || field("BRANCH_NAME").map(String::as_str) != Some(branch)
        {
            continue;
        }
        if let (Some(repo), Some(commit)) = (field("REPO_URL"), field("COMMIT_SHA")) {
            heads.entry(repo.clone()).or_insert_with(|| commit.clone());
        }
    }
    heads
}

impl WarmLeases {
    /// The profiles of the builds, computed at most every [`PROFILES_TTL`]
    /// for every tenant; callers keep what they may see.
    pub async fn profiles(&self, storage: &BesStorage) -> Result<Arc<WarmProfiles>> {
        if let Some((at, profiles)) = &self.state.lock().profiles {
            if at.elapsed() < PROFILES_TTL {
                return Ok(profiles.clone());
            }
        }
        let query = WarmQuery {
            hours: PROFILES_WINDOW_HOURS,
            ..WarmQuery::default()
        };
        let profiles = Arc::new(warm_profiles(storage, &query, |_| true).await?);
        self.state.lock().profiles = Some((Instant::now(), profiles.clone()));
        Ok(profiles)
    }

    /// Leases a profile of `eligible` to `holder`, a producer of one caller,
    /// and records what it published of the profile it already held.
    pub fn lease(
        &self,
        holder: &str,
        request: &LeaseRequest,
        eligible: &[WarmProfile],
    ) -> LeaseAnswer {
        if request.current.is_none() && self.restoring.load(Ordering::Acquire) {
            return LeaseAnswer {
                profile: None,
                expires_in_secs: LEASE_TTL.as_secs(),
                image: None,
            };
        }
        let now = Instant::now();
        let mut state = self.state.lock();
        state.leases.retain(|_, lease| lease.expires > now);
        state.published.retain(|_, p| p.expires > now);
        if state.leases.is_empty() {
            state.recovering_until = now + LEASE_TTL;
        }
        let held: HashSet<String> = state
            .leases
            .iter()
            .filter(|(key, _)| key.as_str() != holder)
            .map(|(_, lease)| lease.profile.clone())
            .collect();
        let producers = if now < state.recovering_until {
            usize::MAX
        } else {
            state.leases.len() + usize::from(!state.leases.contains_key(holder))
        };
        let wanted = request.want.as_deref().and_then(|want| {
            eligible
                .iter()
                .find(|p| p.id == want && !held.contains(&p.id))
        });
        let profile = wanted
            .or_else(|| assign(eligible, &held, request.current.as_deref(), producers))
            .cloned();
        match &profile {
            Some(profile) => {
                state.leases.insert(
                    holder.to_string(),
                    Lease {
                        profile: profile.id.clone(),
                        expires: now + LEASE_TTL,
                    },
                );
                if let Some(published) = request
                    .published
                    .clone()
                    .filter(|_| request.current.as_deref() == Some(profile.id.as_str()))
                {
                    let unchanged = state
                        .published
                        .get(&profile.id)
                        .filter(|p| p.published == published)
                        .map(|p| p.at);
                    let at = unchanged.unwrap_or_else(Utc::now);
                    if let Some(metrics) = &self.metrics {
                        metrics.record_warm_image(&profile.id, at.timestamp() as f64);
                        if unchanged.is_none() {
                            if let Some(round) = &published.round {
                                metrics.record_warm_round(
                                    &profile.id,
                                    round.chunks,
                                    round.uploaded_chunks,
                                    round.uploaded_bytes,
                                    round.warm_secs,
                                    round.publish_secs,
                                );
                            }
                        }
                    }
                    state.published.insert(
                        profile.id.clone(),
                        PublishedAt {
                            published,
                            at,
                            expires: now + PUBLISHED_TTL,
                        },
                    );
                }
            }
            None => {
                state.leases.remove(holder);
            }
        }
        let image = profile.as_ref().and_then(|p| {
            state
                .published
                .get(&p.id)
                .filter(|published| published.expires > now)
                .map(|published| published.published.clone())
        });
        LeaseAnswer {
            profile,
            expires_in_secs: LEASE_TTL.as_secs(),
            image,
        }
    }

    /// Publishes `published`, pushed at `at`, for `profile` unless a producer
    /// already announced an image of it; returns whether it did. Published
    /// images live in the leader's memory: a new leader recovers them from the
    /// images' manifests instead of serving none until each profile's next
    /// round, while every job starts cold. An image older than its lifetime is
    /// left out, and a restored one expires when it would have.
    pub fn restore(&self, profile: &str, published: Published, at: DateTime<Utc>) -> bool {
        let now = Instant::now();
        let Some(left) = (Utc::now() - at)
            .to_std()
            .ok()
            .and_then(|age| PUBLISHED_TTL.checked_sub(age))
        else {
            return false;
        };
        let mut state = self.state.lock();
        if state
            .published
            .get(profile)
            .is_some_and(|p| p.expires > now)
        {
            return false;
        }
        state.published.insert(
            profile.to_string(),
            PublishedAt {
                published,
                at,
                expires: now + left,
            },
        );
        if let Some(metrics) = &self.metrics {
            metrics.record_warm_image(profile, at.timestamp() as f64);
        }
        true
    }

    /// Reports when the image serving each of `jobs` was published, 0 for a
    /// job no image serves, as the prefetch sees it.
    pub fn report_job_images(
        &self,
        profiles: &WarmProfiles,
        jobs: &[String],
        repo_url: Option<&str>,
    ) {
        let Some(metrics) = &self.metrics else {
            return;
        };
        for job in jobs {
            let published = self
                .image_for(profiles, job, repo_url, |_| true)
                .map_or(0.0, |image| image.published_at.timestamp() as f64);
            metrics.record_warm_job_image(job, published);
        }
    }

    /// The profiles of `eligible`, most used first, whose newest image is not
    /// of the commit `heads` names for their repository, was published at
    /// least `min_age` ago, and that no producer holds: what a pool of
    /// producers should warm next. A repository without a known head is left
    /// out, as nothing tells its images are behind. The age coalesces a burst
    /// of commits into one generation per profile instead of one per commit:
    /// a job on an image a few minutes behind only pays for that diff.
    pub fn stale<'a>(
        &self,
        eligible: &'a [WarmProfile],
        heads: &HashMap<String, String>,
        min_age: Duration,
    ) -> Vec<&'a WarmProfile> {
        let now = Instant::now();
        let oldest_fresh = Utc::now() - chrono::Duration::from_std(min_age).unwrap_or_default();
        let state = self.state.lock();
        let held: HashSet<&str> = state
            .leases
            .values()
            .filter(|lease| lease.expires > now)
            .map(|lease| lease.profile.as_str())
            .collect();
        eligible
            .iter()
            .filter(|profile| !held.contains(profile.id.as_str()))
            .filter(|profile| {
                heads.get(&profile.repo_url).is_some_and(|head| {
                    state
                        .published
                        .get(&profile.id)
                        .filter(|p| p.expires > now)
                        .is_none_or(|p| &p.published.commit != head && p.at <= oldest_fresh)
                })
            })
            .collect()
    }

    /// Stops serving `image` for `profile`; returns whether it was served. A
    /// newer image announced meanwhile is kept.
    pub fn withdraw(&self, profile: &str, image: &str) -> bool {
        let mut state = self.state.lock();
        if state
            .published
            .get(profile)
            .is_none_or(|p| p.published.image != image)
        {
            return false;
        }
        state.published.remove(profile);
        true
    }

    /// The image served for each profile, announced or restored and not
    /// expired: everything a job may be told to pull.
    pub fn served(&self) -> Vec<(String, Published)> {
        let now = Instant::now();
        let state = self.state.lock();
        let mut served: Vec<(String, Published)> = state
            .published
            .iter()
            .filter(|(_, p)| p.expires > now)
            .map(|(profile, p)| (profile.clone(), p.published.clone()))
            .collect();
        served.sort_by(|a, b| a.0.cmp(&b.0));
        served
    }

    /// The published image of the profile that served most of `job`'s
    /// builds, among the jobs and profiles `visible` admits by tenant.
    pub fn image_for(
        &self,
        profiles: &WarmProfiles,
        job: &str,
        repo_url: Option<&str>,
        visible: impl Fn(&str) -> bool,
    ) -> Option<WarmImage> {
        let state = self.state.lock();
        let now = Instant::now();
        let mut candidates: Vec<(&String, f64)> = profiles
            .jobs
            .iter()
            .filter(|j| j.name == job && visible(&j.tenant))
            .filter(|j| repo_url.is_none_or(|url| j.repo_url == url))
            .flat_map(|j| j.profiles.iter().map(|(id, share)| (id, *share)))
            .collect();
        candidates.sort_by(|a, b| b.1.total_cmp(&a.1));
        candidates.into_iter().find_map(|(id, share)| {
            let published = state.published.get(id).filter(|p| p.expires > now)?;
            let profile = profiles
                .profiles
                .iter()
                .find(|p| &p.id == id && visible(&p.tenant))?;
            Some(WarmImage {
                published: published.published.clone(),
                published_at: published.at,
                profile: profile.clone(),
                share,
                fallback: false,
            })
        })
    }

    /// The published image of `repo_url`'s busiest profile (most builds, the
    /// newest image among equals) that `visible` admits, for a job no profile
    /// serves: a job on a node without a generation of its own still gets the
    /// checkout and the external repos. Not the newest image: with a producer
    /// Job per profile that changes every round, and every node pulled each
    /// one, 14-24 GB apiece, until their disks filled up.
    pub fn any_image_for(
        &self,
        profiles: &WarmProfiles,
        repo_url: &str,
        visible: impl Fn(&str) -> bool,
    ) -> Option<WarmImage> {
        let state = self.state.lock();
        let now = Instant::now();
        profiles
            .profiles
            .iter()
            .filter(|p| p.repo_url == repo_url && visible(&p.tenant))
            .filter_map(|profile| {
                let published = state
                    .published
                    .get(&profile.id)
                    .filter(|p| p.expires > now)?;
                Some(WarmImage {
                    published: published.published.clone(),
                    published_at: published.at,
                    profile: profile.clone(),
                    share: 0.0,
                    fallback: true,
                })
            })
            .max_by_key(|image| (image.profile.builds, image.published_at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::warm::WarmJob;
    use rbe_core::types::DigestInfo;
    use std::collections::BTreeMap;

    fn profile(id: &str, workspace: &str) -> WarmProfile {
        WarmProfile {
            id: id.to_string(),
            repo_url: "https://git/acme".to_string(),
            workspace: workspace.to_string(),
            startup_options: vec![format!("--output_base={workspace}-ob")],
            ..Default::default()
        }
    }

    fn ranked(ids: &[&str]) -> Vec<WarmProfile> {
        ids.iter()
            .map(|id| profile(id, &format!("/cache/{id}")))
            .collect()
    }

    fn request(producer: &str, current: Option<&str>) -> LeaseRequest {
        LeaseRequest {
            producer: producer.to_string(),
            current: current.map(str::to_string),
            ..Default::default()
        }
    }

    fn leased(answer: LeaseAnswer) -> String {
        answer.profile.map(|p| p.id).unwrap_or_default()
    }

    /// Ends the recovery the first lease starts, as one lease period later.
    fn settle(leases: &WarmLeases) {
        leases.state.lock().recovering_until = Instant::now();
    }

    fn build(metadata: &[(&str, &str)]) -> BuildListItem {
        let metadata: BTreeMap<String, String> = metadata
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        serde_json::from_value(serde_json::json!({
            "invocation_id": "i", "command": "build", "workspace": "/ws",
            "start_time": null, "end_time": null, "duration_ms": 0, "status": "success",
            "total_actions": 0, "cached_actions": 0, "remote_cache_hits": 0,
            "local_actions": 0, "failed_actions": 0, "errors": [], "metadata": metadata,
        }))
        .unwrap()
    }

    fn publish(leases: &WarmLeases, producer: &str, id: &str, commit: &str, all: &[WarmProfile]) {
        let mut renewal = request(producer, Some(id));
        renewal.published = Some(Published {
            image: format!("warm/{id}/1"),
            commit: commit.to_string(),
            generation: "1".to_string(),
            round: None,
        });
        leases.lease(producer, &renewal, all);
    }

    #[test]
    fn a_restored_image_serves_jobs_until_a_producer_announces_another() {
        let all = ranked(&["p"]);
        let leases = WarmLeases::default();
        let restored = Published {
            image: "warm/p/1".to_string(),
            commit: "old".to_string(),
            generation: "1".to_string(),
            round: None,
        };
        assert!(leases.restore("p", restored.clone(), Utc::now()));
        let heads = HashMap::from([("https://git/acme".to_string(), "new".to_string())]);
        assert_eq!(leases.stale(&all, &heads, Duration::ZERO).len(), 1);
        publish(&leases, "producer-0", "p", "new", &all);
        assert!(!leases.restore("p", restored, Utc::now()));
        assert!(leases.stale(&all, &heads, Duration::ZERO).is_empty());
    }

    #[test]
    fn the_served_images_are_every_published_one_still_alive() {
        let leases = WarmLeases::default();
        let image = |profile: &str| Published {
            image: format!("warm/{profile}/1"),
            commit: "c".to_string(),
            generation: "1".to_string(),
            round: None,
        };
        assert!(leases.restore("q", image("q"), Utc::now()));
        assert!(leases.restore("p", image("p"), Utc::now()));
        let expired =
            chrono::Duration::from_std(PUBLISHED_TTL).unwrap() + chrono::Duration::hours(1);
        assert!(!leases.restore("old", image("old"), Utc::now() - expired));
        assert_eq!(
            leases.served(),
            vec![("p".to_string(), image("p")), ("q".to_string(), image("q"))]
        );
    }

    #[test]
    fn an_image_key_is_the_one_every_published_manifest_was_recorded_under() {
        assert_eq!(
            image_key("warm/p/latest"),
            DigestInfo::from_bytes(b"ferrisrbe-image/v1\0warm/p/latest")
        );
    }

    #[test]
    fn a_round_is_counted_once_however_often_its_image_is_renewed() {
        let metrics = Arc::new(Metrics::new());
        let leases = WarmLeases::default().with_metrics(metrics.clone());
        let all = ranked(&["p"]);
        let mut renewal = request("producer-0", Some("p"));
        renewal.published = Some(Published {
            image: "warm/p/2".to_string(),
            commit: "c".to_string(),
            generation: "2".to_string(),
            round: Some(RoundReport {
                chunks: 550,
                uploaded_chunks: 157,
                uploaded_bytes: 4_169 << 20,
                warm_secs: 143.0,
                publish_secs: 156.3,
            }),
        });
        leases.lease("producer-0", &renewal, &all);
        leases.lease("producer-0", &renewal, &all);
        let text = metrics.gather();
        assert!(
            text.contains("rbe_warm_rounds_total{profile=\"p\"} 1"),
            "{text}"
        );
        assert!(
            text.contains("rbe_warm_round_chunks_total{kind=\"uploaded\",profile=\"p\"} 157"),
            "{text}"
        );
        assert!(
            text.contains("rbe_warm_round_chunks_total{kind=\"total\",profile=\"p\"} 550"),
            "{text}"
        );
        assert!(
            text.contains("rbe_warm_image_published_timestamp_seconds{profile=\"p\"}"),
            "{text}"
        );
    }

    #[test]
    fn the_planner_the_launches_and_the_job_images_reach_the_metrics() {
        let metrics = Arc::new(Metrics::new());
        let leases = WarmLeases::default().with_metrics(metrics.clone());
        leases.report_planner(&[("p".to_string(), "pending")]);
        leases.report_planner(&[("p".to_string(), "current")]);
        leases.report_launch("p");
        leases.report_launch("p");

        let warm = WarmProfiles {
            window_hours: 24,
            profiles: ranked(&["p"]),
            jobs: ["served", "other-repo"]
                .map(|name| WarmJob {
                    name: name.to_string(),
                    repo_url: if name == "served" {
                        "https://git/acme".to_string()
                    } else {
                        "https://git/other".to_string()
                    },
                    profiles: BTreeMap::from([("p".to_string(), 1.0)]),
                    ..Default::default()
                })
                .to_vec(),
        };
        let published_at = Utc::now() - chrono::Duration::seconds(60);
        let image = Published {
            image: "warm/p/1".to_string(),
            commit: "c".to_string(),
            generation: "1".to_string(),
            round: None,
        };
        assert!(leases.restore("p", image, published_at));
        let jobs = ["served", "other-repo", "unknown"].map(str::to_string);
        leases.report_job_images(&warm, &jobs, Some("https://git/acme"));

        let text = metrics.gather();
        for line in [
            r#"rbe_warm_profile_state{profile="p",state="current"} 1"#.to_string(),
            r#"rbe_warm_producer_launches_total{profile="p"} 2"#.to_string(),
            format!(
                r#"rbe_warm_job_image_published_timestamp_seconds{{job="served"}} {}"#,
                published_at.timestamp()
            ),
            r#"rbe_warm_job_image_published_timestamp_seconds{job="other-repo"} 0"#.to_string(),
            r#"rbe_warm_job_image_published_timestamp_seconds{job="unknown"} 0"#.to_string(),
        ] {
            assert!(
                text.lines().any(|l| l == line),
                "missing {line:?} in\n{text}"
            );
        }
        assert!(!text.contains(r#"state="pending""#), "{text}");
    }

    #[test]
    fn leases_without_metrics_report_nowhere() {
        let leases = WarmLeases::default();
        leases.report_planner(&[("p".to_string(), "current")]);
        leases.report_launch("p");
        leases.report_job_images(
            &WarmProfiles {
                window_hours: 24,
                profiles: ranked(&["p"]),
                jobs: Vec::new(),
            },
            &["job".to_string()],
            None,
        );
    }

    #[test]
    fn a_lease_names_the_image_the_leader_serves_for_the_profile() {
        let all = ranked(&["p"]);
        let leases = WarmLeases::default();
        let answer = leases.lease("producer-0", &request("producer-0", None), &all);
        assert_eq!(answer.profile.as_ref().map(|p| p.id.as_str()), Some("p"));
        assert_eq!(answer.image, None);
        let restored = Published {
            image: "warm/p/7".to_string(),
            commit: "c".to_string(),
            generation: "7".to_string(),
            round: None,
        };
        assert!(leases.restore("p", restored.clone(), Utc::now()));
        let answer = leases.lease("producer-0", &request("producer-0", Some("p")), &all);
        assert_eq!(answer.image, Some(restored));
    }

    #[test]
    fn an_image_from_before_a_weekend_is_still_restored() {
        let leases = WarmLeases::default();
        let published = Published {
            image: "warm/p/1".to_string(),
            commit: "c".to_string(),
            generation: "1".to_string(),
            round: None,
        };
        assert!(leases.restore("p", published, Utc::now() - chrono::Duration::hours(62)));
    }

    #[test]
    fn an_image_older_than_its_lifetime_is_not_restored() {
        let leases = WarmLeases::default();
        let published = Published {
            image: "warm/p/1".to_string(),
            commit: "c".to_string(),
            generation: "1".to_string(),
            round: None,
        };
        let at = Utc::now()
            - chrono::Duration::from_std(PUBLISHED_TTL).unwrap()
            - chrono::Duration::minutes(1);
        assert!(!leases.restore("p", published, at));
    }

    #[test]
    fn no_new_round_starts_before_the_published_images_are_restored() {
        let leases = WarmLeases::default();
        let profiles = ranked(&["a", "b"]);
        assert_eq!(
            leased(leases.lease("p0", &request("p0", None), &profiles)),
            "a"
        );

        leases.await_restore();
        assert_eq!(
            leased(leases.lease("p1", &request("p1", None), &profiles)),
            "",
            "a round started before the leader restored its images"
        );
        assert_eq!(
            leased(leases.lease("p0", &request("p0", Some("a")), &profiles)),
            "a",
            "a round in progress lost its profile while the leader restored"
        );

        leases.restored();
        assert_eq!(
            leased(leases.lease("p1", &request("p1", None), &profiles)),
            "b"
        );
    }

    #[test]
    fn a_producer_gets_the_profile_it_wants_whatever_its_rank_unless_another_holds_it() {
        let leases = WarmLeases::default();
        let profiles = ranked(&["a", "b", "c"]);
        let mut want_c = request("p0", None);
        want_c.want = Some("c".to_string());
        assert_eq!(leased(leases.lease("p0", &want_c, &profiles)), "c");
        let mut also_c = request("p1", None);
        also_c.want = Some("c".to_string());
        assert_eq!(leased(leases.lease("p1", &also_c, &profiles)), "a");
        let mut unknown = request("p2", None);
        unknown.want = Some("z".to_string());
        assert_eq!(leased(leases.lease("p2", &unknown, &profiles)), "b");
    }

    #[test]
    fn stale_profiles_are_those_behind_the_branch_head_that_nobody_warms() {
        let leases = WarmLeases::default();
        let profiles = ranked(&["fresh", "behind", "never", "held"]);
        publish(&leases, "p0", "fresh", "head", &profiles);
        publish(&leases, "p1", "behind", "old", &profiles);
        leases.lease("p2", &request("p2", Some("held")), &profiles);
        leases
            .state
            .lock()
            .leases
            .retain(|holder, _| holder == "p2");
        let heads = HashMap::from([("https://git/acme".to_string(), "head".to_string())]);
        let stale: Vec<&str> = leases
            .stale(&profiles, &heads, Duration::ZERO)
            .iter()
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(stale, ["behind", "never"]);
        assert!(leases
            .stale(&profiles, &HashMap::new(), Duration::ZERO)
            .is_empty());
    }

    #[test]
    fn an_image_younger_than_the_minimum_age_is_not_stale_yet() {
        let leases = WarmLeases::default();
        let profiles = ranked(&["behind", "never"]);
        publish(&leases, "p1", "behind", "old", &profiles);
        leases.state.lock().leases.clear();
        let heads = HashMap::from([("https://git/acme".to_string(), "head".to_string())]);
        let stale = |min_age| -> Vec<&str> {
            leases
                .stale(&profiles, &heads, min_age)
                .iter()
                .map(|p| p.id.as_str())
                .collect()
        };
        assert_eq!(stale(Duration::from_secs(1200)), ["never"]);
        assert_eq!(stale(Duration::ZERO), ["behind", "never"]);
    }

    #[test]
    fn the_branch_head_is_the_newest_build_of_the_branch_that_is_not_a_replay() {
        let builds = [
            build(&[
                ("BRANCH_NAME", "feature"),
                ("REPO_URL", "r"),
                ("COMMIT_SHA", "f"),
            ]),
            build(&[
                ("BRANCH_NAME", "main"),
                ("REPO_URL", "r"),
                ("COMMIT_SHA", "replayed"),
                ("FERRIS_PROFILE", "p"),
            ]),
            build(&[
                ("BRANCH_NAME", "main"),
                ("REPO_URL", "r"),
                ("COMMIT_SHA", "new"),
            ]),
            build(&[
                ("BRANCH_NAME", "main"),
                ("REPO_URL", "r"),
                ("COMMIT_SHA", "old"),
            ]),
            build(&[("BRANCH_NAME", "main"), ("COMMIT_SHA", "no-repo")]),
        ];
        assert_eq!(
            branch_heads(&builds, "main"),
            HashMap::from([("r".to_string(), "new".to_string())])
        );
    }

    #[test]
    fn a_profile_fits_a_producer_of_its_repository_with_its_paths_on_the_volume() {
        let p = profile("lint", "/home/podman/.cache/ws");
        assert!(fits(&p, &[], ""));
        assert!(fits(
            &p,
            &["https://git/acme".to_string()],
            "/home/podman/.cache"
        ));
        assert!(fits(&p, &[], "/home/podman/.cache/"));
        assert!(!fits(&p, &["https://git/other".to_string()], ""));
        assert!(!fits(&p, &[], "/home/podman/.cache/ws2"));
        let mut elsewhere = p.clone();
        elsewhere.startup_options = vec!["--output_base=/tmp/ob".to_string()];
        assert!(!fits(&elsewhere, &[], "/home/podman/.cache"));
    }

    #[test]
    fn producers_take_the_best_ranked_profiles_nobody_holds() {
        let leases = WarmLeases::default();
        let profiles = ranked(&["a", "b", "c", "d"]);
        assert_eq!(
            leased(leases.lease("p0", &request("p0", None), &profiles)),
            "a"
        );
        assert_eq!(
            leased(leases.lease("p1", &request("p1", None), &profiles)),
            "b"
        );
        assert_eq!(
            leased(leases.lease("p2", &request("p2", None), &profiles)),
            "c"
        );
        assert_eq!(
            leased(leases.lease("p0", &request("p0", Some("a")), &profiles)),
            "a",
            "a renewal keeps the profile"
        );
    }

    #[test]
    fn a_reordering_among_the_warmed_profiles_moves_nobody() {
        let leases = WarmLeases::default();
        let before = ranked(&["a", "b", "c", "d"]);
        for (producer, id) in [("p0", "a"), ("p1", "b"), ("p2", "c")] {
            assert_eq!(
                leased(leases.lease(producer, &request(producer, None), &before)),
                id
            );
        }
        settle(&leases);
        let after = ranked(&["c", "a", "b", "d"]);
        for (producer, id) in [("p0", "a"), ("p1", "b"), ("p2", "c")] {
            assert_eq!(
                leased(leases.lease(producer, &request(producer, Some(id)), &after)),
                id
            );
        }
    }

    #[test]
    fn a_profile_that_drops_out_of_the_warmed_ones_gives_way_to_the_new_one() {
        let leases = WarmLeases::default();
        let before = ranked(&["a", "b", "c"]);
        assert_eq!(
            leased(leases.lease("p0", &request("p0", None), &before)),
            "a"
        );
        assert_eq!(
            leased(leases.lease("p1", &request("p1", None), &before)),
            "b"
        );
        settle(&leases);
        let after = ranked(&["a", "new", "c", "b"]);
        assert_eq!(
            leased(leases.lease("p1", &request("p1", Some("b")), &after)),
            "new"
        );
    }

    #[test]
    fn a_failover_gives_each_producer_back_what_it_holds() {
        let leases = WarmLeases::default();
        let profiles = ranked(&["a", "b", "c"]);
        let back: Vec<String> = [("p2", "c"), ("p0", "a"), ("p1", "b")]
            .iter()
            .map(|(producer, id)| {
                leased(leases.lease(producer, &request(producer, Some(id)), &profiles))
            })
            .collect();
        assert_eq!(back, vec!["c", "a", "b"]);
    }

    #[test]
    fn a_job_gets_the_published_image_of_the_profile_that_served_it_most() {
        let leases = WarmLeases::default();
        let profiles = ranked(&["build", "test"]);
        let mut shares = BTreeMap::new();
        shares.insert("build".to_string(), 0.75);
        shares.insert("test".to_string(), 0.25);
        let warm = WarmProfiles {
            window_hours: 24,
            profiles: profiles.clone(),
            jobs: vec![WarmJob {
                name: "quality:build".to_string(),
                repo_url: "https://git/acme".to_string(),
                builds: 8,
                sampled: 8,
                profiles: shares,
                ..Default::default()
            }],
        };
        let image = |name: &str| Published {
            image: format!("warm/{name}"),
            commit: "abc".to_string(),
            generation: "1".to_string(),
            round: None,
        };
        assert!(leases
            .image_for(&warm, "quality:build", None, |_| true)
            .is_none());

        leases.lease("p1", &request("p1", None), &ranked(&["test"]));
        let mut publish = request("p1", Some("test"));
        publish.published = Some(image("test"));
        leases.lease("p1", &publish, &ranked(&["test"]));
        let served = leases
            .image_for(&warm, "quality:build", None, |_| true)
            .unwrap();
        assert_eq!(served.published, image("test"));
        assert_eq!(served.share, 0.25);

        leases.lease("p0", &request("p0", None), &profiles);
        let mut publish = request("p0", Some("build"));
        publish.published = Some(image("build"));
        leases.lease("p0", &publish, &profiles);
        let served = leases
            .image_for(&warm, "quality:build", Some("https://git/acme"), |_| true)
            .unwrap();
        assert_eq!(served.published, image("build"));
        assert!(leases
            .image_for(&warm, "quality:build", Some("https://git/other"), |_| true)
            .is_none());
        assert!(leases
            .image_for(&warm, "quality:build", None, |_| false)
            .is_none());
        assert!(!served.fallback);
    }

    #[test]
    fn a_job_no_profile_serves_falls_back_to_the_image_of_the_busiest_profile_of_its_repository() {
        let leases = WarmLeases::default();
        let mut profiles = ranked(&["build", "test", "deploy"]);
        profiles[0].builds = 300;
        profiles[1].builds = 300;
        profiles[2].builds = 12;
        let warm = WarmProfiles {
            window_hours: 24,
            profiles: profiles.clone(),
            jobs: Vec::new(),
        };
        assert!(leases
            .any_image_for(&warm, "https://git/acme", |_| true)
            .is_none());
        for (producer, id) in [("p0", "build"), ("p1", "test"), ("p2", "deploy")] {
            leases.lease(producer, &request(producer, None), &ranked(&[id]));
            let mut publish = request(producer, Some(id));
            publish.published = Some(Published {
                image: format!("warm/{id}"),
                commit: "abc".to_string(),
                generation: "1".to_string(),
                round: None,
            });
            leases.lease(producer, &publish, &ranked(&[id]));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let image = leases
            .any_image_for(&warm, "https://git/acme", |_| true)
            .unwrap();
        assert_eq!(image.published.image, "warm/test");
        assert!(image.fallback);
        assert_eq!(image.share, 0.0);
        assert!(leases
            .any_image_for(&warm, "https://git/other", |_| true)
            .is_none());
        assert!(leases
            .any_image_for(&warm, "https://git/acme", |_| false)
            .is_none());
    }

    #[test]
    fn an_image_is_only_recorded_for_the_profile_the_producer_keeps() {
        let leases = WarmLeases::default();
        let profiles = ranked(&["a"]);
        leases.lease("p0", &request("p0", None), &profiles);
        let mut stale = request("p1", Some("a"));
        stale.published = Some(Published {
            image: "warm/a".to_string(),
            commit: "old".to_string(),
            generation: "0".to_string(),
            round: None,
        });
        assert_eq!(leased(leases.lease("p1", &stale, &profiles)), "");
        assert!(leases.state.lock().published.is_empty());
    }
}
