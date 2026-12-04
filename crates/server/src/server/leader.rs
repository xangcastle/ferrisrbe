//! Leader election over a Kubernetes `Lease`, enabled by `FERRIS_LEADER_LEASE`.
//!
//! Every replica competes once its warm-ups finish, so a replica still
//! loading its disk never leads. The holder renews the lease every
//! `FERRIS_LEADER_RETRY_MS`; the others take it over once it has gone
//! `FERRIS_LEADER_LEASE_SECS` without a renewal. Updates carry the lease's
//! `resourceVersion`, so two replicas never both win the same round.
//!
//! The leader labels its own pod `role=leader`, which is what the leader
//! Service selects, after removing that label from every other pod: a leader
//! that hung and resumes no longer receives new connections. It starts
//! leading only once those labels are off, and the takeover ends within
//! `FERRIS_LEADER_RENEW_SECS` of winning the lease, before another replica could
//! take it. A leader that cannot renew within `FERRIS_LEADER_RENEW_SECS` exits;
//! its container restarts as a standby, and the exit closes the connections
//! it still held, which a Service change alone would leave open.
//!
//! On shutdown [`Elector::release`] hands the lease back at once, so the
//! next replica leads within one retry period instead of after expiry.
//!
//! Every competing replica publishes on its pod how many bytes its data
//! volume holds. A leader that sees a Ready replica holding at least twice
//! as much, and `FERRIS_LEADER_HANDOVER_MIN_GB` more, hands over: a replica
//! that won on an empty volume (a cutover, a recreated volume) would
//! otherwise serve a cold cache and an empty build history until its next
//! restart. [`Elector::handed_over`] resolves and the server shuts down as on
//! `SIGTERM`; its container restarts as a standby.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use tokio::sync::Notify;
use tracing::{error, info, warn};

use rbe_core::readiness::Readiness;
use rbe_core::role::RoleControl;
use rbe_kube::Kube;

const CANDIDACY_ANNOTATION: &str = "ferrisrbe/candidacy";
const CANDIDACY_EVERY: Duration = Duration::from_secs(30);
/// A candidacy older than this belongs to a replica that stopped competing.
const CANDIDACY_FRESH: Duration = Duration::from_secs(90);
const GIB: u64 = 1 << 30;

/// Election settings, from the environment.
#[derive(Debug, Clone)]
pub struct ElectionConfig {
    pub lease: String,
    pub namespace: String,
    /// This replica's identity in the lease: its pod name.
    pub identity: String,
    /// Selects the pods that compete, e.g. `app=rbe-cache`.
    pub pod_selector: String,
    pub label_key: String,
    pub label_value: String,
    pub lease_duration: Duration,
    pub renew_deadline: Duration,
    pub retry_period: Duration,
    /// Hand over to a replica holding this many more bytes on disk, and at
    /// least twice as many; `0` never hands over.
    pub handover_min_gap: u64,
}

impl ElectionConfig {
    /// `None` when `FERRIS_LEADER_LEASE` is unset: no election, one leader.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let Ok(lease) = rbe_core::env::var("FERRIS_LEADER_LEASE") else {
            return Ok(None);
        };
        let identity = std::env::var("POD_NAME")
            .map_err(|_| anyhow::anyhow!("FERRIS_LEADER_LEASE needs POD_NAME (downward API)"))?;
        let namespace = match std::env::var("POD_NAMESPACE") {
            Ok(ns) => ns,
            Err(_) => rbe_kube::service_account_namespace()?,
        };
        let secs =
            |key: &str, default: u64| Duration::from_secs(rbe_core::env::parsed_or(key, default));
        let config = Self {
            lease,
            namespace,
            identity,
            pod_selector: rbe_core::env::var("FERRIS_LEADER_POD_SELECTOR")
                .unwrap_or_else(|_| "app=rbe-cache".to_string()),
            label_key: "role".to_string(),
            label_value: "leader".to_string(),
            lease_duration: secs("FERRIS_LEADER_LEASE_SECS", 15),
            renew_deadline: secs("FERRIS_LEADER_RENEW_SECS", 10),
            retry_period: Duration::from_millis(rbe_core::env::parsed_or(
                "FERRIS_LEADER_RETRY_MS",
                1000,
            )),
            handover_min_gap: rbe_core::env::parsed_or::<u64>("FERRIS_LEADER_HANDOVER_MIN_GB", 20)
                .saturating_mul(GIB),
        };
        if config.renew_deadline >= config.lease_duration {
            anyhow::bail!("FERRIS_LEADER_RENEW_SECS must be shorter than FERRIS_LEADER_LEASE_SECS");
        }
        Ok(Some(config))
    }
}

/// The lease fields an election round reads.
#[derive(Debug, Clone, PartialEq, Default)]
struct LeaseState {
    holder: Option<String>,
    renew_time: Option<DateTime<Utc>>,
    duration: Option<Duration>,
}

#[derive(Debug, PartialEq)]
enum Round {
    /// The lease is ours: renew it.
    Renew,
    /// Free or expired: take it.
    Acquire,
    /// Another replica holds a live lease.
    Wait,
}

/// `step` run until `deadline`, when there is one; `None` if it was still
/// pending then. A leader's Kubernetes calls take up to their HTTP timeout
/// each, longer than the renew deadline leaves: without this a stalled call
/// kept it leading after a standby had taken the expired lease.
async fn before<T>(
    deadline: Option<Instant>,
    step: impl std::future::Future<Output = T>,
) -> Option<T> {
    match deadline {
        Some(at) => tokio::time::timeout_at(tokio::time::Instant::from_std(at), step)
            .await
            .ok(),
        None => Some(step.await),
    }
}

fn decide(lease: &LeaseState, me: &str, now: DateTime<Utc>) -> Round {
    match lease.holder.as_deref() {
        Some(holder) if holder == me => Round::Renew,
        None | Some("") => Round::Acquire,
        Some(_) => {
            let (Some(renewed), Some(duration)) = (lease.renew_time, lease.duration) else {
                return Round::Acquire;
            };
            match chrono::Duration::from_std(duration) {
                Ok(duration) if renewed + duration > now => Round::Wait,
                _ => Round::Acquire,
            }
        }
    }
}

/// A competing replica as its pod shows it.
#[derive(Debug, Clone, PartialEq)]
struct Candidate {
    pod: String,
    disk_used: u64,
}

/// The other Ready pods with a candidacy published within [`CANDIDACY_FRESH`].
fn candidates(pods: &Value, me: &str, now: DateTime<Utc>) -> Vec<Candidate> {
    let fresh = chrono::Duration::from_std(CANDIDACY_FRESH).unwrap_or_default();
    pods["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|pod| {
            let name = pod["metadata"]["name"].as_str()?;
            let ready = pod["status"]["conditions"]
                .as_array()?
                .iter()
                .any(|c| c["type"] == "Ready" && c["status"] == "True");
            let candidacy: Value = serde_json::from_str(
                pod["metadata"]["annotations"][CANDIDACY_ANNOTATION].as_str()?,
            )
            .ok()?;
            let at = DateTime::parse_from_rfc3339(candidacy["at"].as_str()?).ok()?;
            let disk_used = candidacy["disk_used_bytes"].as_u64()?;
            (name != me && ready && at.with_timezone(&Utc) + fresh > now).then(|| Candidate {
                pod: name.to_string(),
                disk_used,
            })
        })
        .collect()
}

/// The candidate this leader should hand over to, if any.
fn successor(disk_used: u64, candidates: &[Candidate], min_gap: u64) -> Option<&Candidate> {
    if min_gap == 0 {
        return None;
    }
    candidates
        .iter()
        .filter(|c| {
            c.disk_used >= disk_used.saturating_mul(2)
                && c.disk_used.saturating_sub(disk_used) >= min_gap
        })
        .max_by_key(|c| c.disk_used)
}

/// Bytes in use on the filesystem holding `path`.
#[allow(
    clippy::useless_conversion,
    reason = "statvfs field widths differ between Linux and macOS"
)]
fn disk_used_bytes(path: &Path) -> std::io::Result<u64> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let used_blocks = u64::from(stat.f_blocks).saturating_sub(u64::from(stat.f_bfree));
    Ok(used_blocks.saturating_mul(u64::from(stat.f_frsize)))
}

fn micro_time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn lease_state(lease: &Value) -> LeaseState {
    let spec = &lease["spec"];
    LeaseState {
        holder: spec["holderIdentity"].as_str().map(str::to_string),
        renew_time: spec["renewTime"]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc)),
        duration: spec["leaseDurationSeconds"]
            .as_u64()
            .map(Duration::from_secs),
    }
}

/// Runs the election and owns the `role=leader` label.
pub struct Elector {
    config: ElectionConfig,
    kube: Kube,
    released: AtomicBool,
    /// The data volume whose usage this replica publishes.
    data_dir: PathBuf,
    handover: Notify,
}

impl Elector {
    pub fn new(config: ElectionConfig, data_dir: impl Into<PathBuf>) -> anyhow::Result<Self> {
        Ok(Self {
            config,
            kube: Kube::in_cluster()?,
            released: AtomicBool::new(false),
            data_dir: data_dir.into(),
            handover: Notify::new(),
        })
    }

    #[cfg(test)]
    fn at(config: ElectionConfig, kube: Kube) -> Self {
        Self {
            config,
            kube,
            released: AtomicBool::new(false),
            data_dir: PathBuf::new(),
            handover: Notify::new(),
        }
    }

    /// Resolves once this leader decided to hand over to a warmer replica.
    pub async fn handed_over(&self) {
        self.handover.notified().await;
    }

    fn lease_path(&self) -> String {
        format!(
            "/apis/coordination.k8s.io/v1/namespaces/{}/leases/{}",
            self.config.namespace, self.config.lease
        )
    }

    fn pod_path(&self, pod: &str) -> String {
        format!("/api/v1/namespaces/{}/pods/{pod}", self.config.namespace)
    }

    async fn label(&self, pod: &str, value: Option<&str>) -> anyhow::Result<()> {
        let patch = json!({"metadata": {"labels": {&self.config.label_key: value}}});
        let (status, body) = self
            .kube
            .call(
                Method::PATCH,
                &self.pod_path(pod),
                Some(("application/merge-patch+json", patch)),
            )
            .await?;
        if !status.is_success() && status != StatusCode::NOT_FOUND {
            anyhow::bail!("labelling pod {pod}: {status} {body}");
        }
        Ok(())
    }

    async fn list_pods(&self, selector: &str) -> anyhow::Result<Value> {
        let path = format!(
            "/api/v1/namespaces/{}/pods?labelSelector={}",
            self.config.namespace,
            selector.replace('=', "%3D").replace(',', "%2C")
        );
        let (status, pods) = self.kube.call(Method::GET, &path, None).await?;
        if !status.is_success() {
            anyhow::bail!("listing pods {selector}: {status} {pods}");
        }
        Ok(pods)
    }

    /// Removes the leader label from every other pod that carries it.
    async fn fence_others(&self) -> anyhow::Result<()> {
        let selector = format!(
            "{},{}={}",
            self.config.pod_selector, self.config.label_key, self.config.label_value
        );
        let pods = self.list_pods(&selector).await?;
        for pod in pods["items"].as_array().into_iter().flatten() {
            let Some(name) = pod["metadata"]["name"].as_str() else {
                continue;
            };
            if name != self.config.identity {
                self.label(name, None).await?;
                info!("Removed the leader label from pod {}", name);
            }
        }
        Ok(())
    }

    /// Publishes this replica's disk usage on its pod and, when `leading`,
    /// returns the replica to hand over to.
    async fn candidacy(&self, leading: bool) -> anyhow::Result<Option<Candidate>> {
        let disk_used = disk_used_bytes(&self.data_dir)?;
        let now = Utc::now();
        let candidacy = json!({"disk_used_bytes": disk_used, "at": micro_time(now)});
        let patch =
            json!({"metadata": {"annotations": {CANDIDACY_ANNOTATION: candidacy.to_string()}}});
        let (status, body) = self
            .kube
            .call(
                Method::PATCH,
                &self.pod_path(&self.config.identity),
                Some(("application/merge-patch+json", patch)),
            )
            .await?;
        if !status.is_success() {
            anyhow::bail!("publishing the candidacy: {status} {body}");
        }
        if !leading || self.config.handover_min_gap == 0 {
            return Ok(None);
        }
        let pods = self.list_pods(&self.config.pod_selector).await?;
        let others = candidates(&pods, &self.config.identity, now);
        let successor = successor(disk_used, &others, self.config.handover_min_gap).cloned();
        if let Some(successor) = &successor {
            info!(
                "Handing over to {}: its volume holds {} GiB, this one {} GiB",
                successor.pod,
                successor.disk_used / GIB,
                disk_used / GIB
            );
        }
        Ok(successor)
    }

    /// One election round: whether this replica holds the lease afterwards.
    async fn round(&self) -> anyhow::Result<bool> {
        let now = Utc::now();
        let (status, mut lease) = self
            .kube
            .call(Method::GET, &self.lease_path(), None)
            .await?;
        if status == StatusCode::NOT_FOUND {
            let created = json!({
                "apiVersion": "coordination.k8s.io/v1",
                "kind": "Lease",
                "metadata": {"name": self.config.lease, "namespace": self.config.namespace},
                "spec": {
                    "holderIdentity": self.config.identity,
                    "leaseDurationSeconds": self.config.lease_duration.as_secs(),
                    "acquireTime": micro_time(now),
                    "renewTime": micro_time(now),
                    "leaseTransitions": 0,
                },
            });
            let path = format!(
                "/apis/coordination.k8s.io/v1/namespaces/{}/leases",
                self.config.namespace
            );
            let (status, body) = self
                .kube
                .call(Method::POST, &path, Some(("application/json", created)))
                .await?;
            return match status {
                s if s.is_success() => Ok(true),
                StatusCode::CONFLICT => Ok(false),
                s => anyhow::bail!("creating lease: {s} {body}"),
            };
        }
        if !status.is_success() {
            anyhow::bail!("reading lease: {status} {lease}");
        }
        let round = decide(&lease_state(&lease), &self.config.identity, now);
        if round == Round::Wait {
            return Ok(false);
        }
        let spec = &mut lease["spec"];
        if round == Round::Acquire {
            let transitions = spec["leaseTransitions"].as_i64().unwrap_or(0);
            spec["leaseTransitions"] = json!(transitions + 1);
            spec["acquireTime"] = json!(micro_time(now));
            spec["holderIdentity"] = json!(self.config.identity);
        }
        spec["leaseDurationSeconds"] = json!(self.config.lease_duration.as_secs());
        spec["renewTime"] = json!(micro_time(now));
        let (status, body) = self
            .kube
            .call(
                Method::PUT,
                &self.lease_path(),
                Some(("application/json", lease)),
            )
            .await?;
        match status {
            s if s.is_success() => Ok(true),
            StatusCode::CONFLICT => Ok(false),
            s => anyhow::bail!("updating lease: {s} {body}"),
        }
    }

    /// Competes for the lease until [`Self::release`]; exits the process when
    /// a held lease cannot be renewed in time.
    pub async fn run(self: Arc<Self>, control: Arc<RoleControl>, readiness: Arc<Readiness>) {
        if let Err(e) = self.label(&self.config.identity, None).await {
            warn!("Could not clear a stale leader label: {}", e);
        }
        while !readiness.is_ready() {
            tokio::time::sleep(self.config.retry_period).await;
        }
        info!(
            "Competing for lease {}/{} as {}",
            self.config.namespace, self.config.lease, self.config.identity
        );
        let mut leading = false;
        let mut handing_over = false;
        let mut renewed = Instant::now();
        let mut candidacy: Option<Instant> = None;
        let mut ticker = tokio::time::interval(self.config.retry_period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if self.released.load(Ordering::Acquire) {
                return;
            }
            let renewing_by = leading.then(|| renewed + self.config.renew_deadline);
            match before(renewing_by, self.round()).await {
                None => self.lost("renewing the lease did not finish before the renew deadline"),
                Some(Ok(true)) => {
                    renewed = Instant::now();
                    if !leading {
                        leading = true;
                        let by = renewed + self.config.renew_deadline;
                        if self.take_over(&control, by).await.is_none() {
                            self.lost("taking over did not finish before the renew deadline");
                        }
                        info!("Leading as {}", self.config.identity);
                    }
                }
                Some(Ok(false)) if leading => self.lost("another replica holds the lease"),
                Some(Ok(false)) => {}
                Some(Err(e)) => warn!("Leader election round failed: {}", e),
            }
            if leading && renewed.elapsed() > self.config.renew_deadline {
                self.lost("the lease could not be renewed in time");
            }
            if !handing_over && candidacy.is_none_or(|at| at.elapsed() >= CANDIDACY_EVERY) {
                candidacy = Some(Instant::now());
                let candidacy_by = leading.then(|| renewed + self.config.renew_deadline / 2);
                match before(candidacy_by, self.candidacy(leading)).await {
                    Some(Ok(Some(_))) => {
                        handing_over = true;
                        self.handover.notify_one();
                    }
                    Some(Ok(None)) => {}
                    Some(Err(e)) => warn!("Leader candidacy: {}", e),
                    None => warn!("Leader candidacy did not finish in time; retried later"),
                }
            }
        }
    }

    /// Fences the previous leader, then leads and labels this pod as the
    /// leader, all before `deadline`, which comes before the lease could
    /// pass to another replica; `None` when it does not finish in time. A
    /// call that fails only warns: the lease is what decides who leads.
    async fn take_over(&self, control: &RoleControl, deadline: Instant) -> Option<()> {
        if let Err(e) = before(Some(deadline), self.fence_others()).await? {
            warn!("Could not fence the previous leader: {}", e);
        }
        control.set_leader(true);
        let labelled = self.label(&self.config.identity, Some(&self.config.label_value));
        if let Err(e) = before(Some(deadline), labelled).await? {
            warn!("Could not label this pod as leader: {}", e);
        }
        Some(())
    }

    fn lost(&self, why: &str) -> ! {
        if self.released.load(Ordering::Acquire) {
            info!("Lease released; leaving the election");
            std::process::exit(0);
        }
        error!(
            "Lost the leader lease: {}; exiting so every stream reconnects to the new leader",
            why
        );
        std::process::exit(1)
    }

    /// Stops competing and, if this replica holds the lease, frees it so the
    /// next replica leads within one retry period.
    pub async fn release(&self) {
        self.released.store(true, Ordering::Release);
        let Ok((status, mut lease)) = self.kube.call(Method::GET, &self.lease_path(), None).await
        else {
            return;
        };
        if !status.is_success()
            || lease["spec"]["holderIdentity"].as_str() != Some(&self.config.identity)
        {
            return;
        }
        lease["spec"]["holderIdentity"] = json!("");
        lease["spec"]["leaseDurationSeconds"] = json!(1);
        match self
            .kube
            .call(
                Method::PUT,
                &self.lease_path(),
                Some(("application/json", lease)),
            )
            .await
        {
            Ok((status, _)) if status.is_success() => info!("Released the leader lease"),
            Ok((status, body)) => warn!("Releasing the lease: {} {}", status, body),
            Err(e) => warn!("Releasing the lease: {}", e),
        }
        if let Err(e) = self.label(&self.config.identity, None).await {
            warn!("Could not remove the leader label: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + secs, 0).unwrap()
    }

    fn held_by(holder: &str, renewed: i64) -> LeaseState {
        LeaseState {
            holder: Some(holder.into()),
            renew_time: Some(at(renewed)),
            duration: Some(Duration::from_secs(6)),
        }
    }

    #[tokio::test]
    async fn a_step_still_pending_at_its_deadline_is_cut_there() {
        let started = Instant::now();
        let stalled = tokio::time::sleep(Duration::from_secs(30));
        assert!(before(Some(started + Duration::from_millis(50)), stalled)
            .await
            .is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(
            before(Some(Instant::now() + Duration::from_secs(5)), async { 7 }).await,
            Some(7)
        );
        assert_eq!(before(None, async { 7 }).await, Some(7));
    }

    #[test]
    fn the_holder_renews() {
        assert_eq!(decide(&held_by("a", 0), "a", at(100)), Round::Renew);
    }

    #[test]
    fn a_live_lease_of_another_replica_waits() {
        assert_eq!(decide(&held_by("a", 0), "b", at(5)), Round::Wait);
    }

    #[test]
    fn an_expired_or_released_lease_is_taken() {
        assert_eq!(decide(&held_by("a", 0), "b", at(7)), Round::Acquire);
        assert_eq!(decide(&held_by("", 0), "b", at(1)), Round::Acquire);
        assert_eq!(decide(&LeaseState::default(), "b", at(1)), Round::Acquire);
    }

    fn pod(name: &str, ready: bool, disk_used: u64, at: &str) -> Value {
        let candidacy = json!({"disk_used_bytes": disk_used, "at": at}).to_string();
        json!({
            "metadata": {"name": name, "annotations": {CANDIDACY_ANNOTATION: candidacy}},
            "status": {"conditions": [
                {"type": "Ready", "status": if ready { "True" } else { "False" }},
            ]},
        })
    }

    #[test]
    fn only_fresh_ready_peers_are_candidates() {
        let now = DateTime::parse_from_rfc3339("2026-10-13T22:45:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let pods = json!({"items": [
            pod("rbe-cache-0", true, 150 * GIB, "2026-10-13T22:44:40Z"),
            pod("rbe-cache-1", true, 1, "2026-10-13T22:44:50Z"),
            pod("rbe-cache-2", false, 150 * GIB, "2026-10-13T22:44:40Z"),
            pod("rbe-cache-3", true, 150 * GIB, "2026-10-13T22:40:00Z"),
            {"metadata": {"name": "rbe-cache-4"}, "status": {"conditions": [{"type": "Ready", "status": "True"}]}},
        ]});
        assert_eq!(
            candidates(&pods, "rbe-cache-1", now),
            vec![Candidate {
                pod: "rbe-cache-0".into(),
                disk_used: 150 * GIB
            }]
        );
    }

    #[test]
    fn hands_over_only_to_a_much_warmer_replica() {
        let warm = |disk_used| {
            vec![Candidate {
                pod: "rbe-cache-0".into(),
                disk_used,
            }]
        };
        let gap = 20 * GIB;
        assert!(successor(2 * GIB, &warm(150 * GIB), gap).is_some());
        assert!(successor(100 * GIB, &warm(150 * GIB), gap).is_none());
        assert!(successor(2 * GIB, &warm(10 * GIB), gap).is_none());
        assert!(successor(2 * GIB, &warm(150 * GIB), 0).is_none());
    }

    #[test]
    fn measures_the_disk_holding_a_path() {
        assert!(disk_used_bytes(Path::new(".")).unwrap() > 0);
    }

    #[test]
    fn reads_the_spec_kubernetes_writes() {
        let lease = json!({"spec": {
            "holderIdentity": "rbe-cache-1",
            "renewTime": "2026-10-12T22:31:45.670123Z",
            "leaseDurationSeconds": 6,
        }});
        let state = lease_state(&lease);
        assert_eq!(state.holder.as_deref(), Some("rbe-cache-1"));
        assert_eq!(state.duration, Some(Duration::from_secs(6)));
        assert_eq!(
            micro_time(state.renew_time.unwrap()),
            "2026-10-12T22:31:45.670123Z"
        );
    }

    /// An API server whose pod listing (the old leader `rbe-cache-0`,
    /// labelled) answers after `delay` and whose patch of this replica's
    /// pod `rbe-cache-1` answers after `own_delay`, recording each label
    /// patch.
    async fn election_over(
        dir: &std::path::Path,
        delay: Duration,
        own_delay: Duration,
    ) -> (Elector, Arc<std::sync::Mutex<Vec<(String, Value)>>>) {
        use axum::extract::{Path as UrlPath, State};
        use axum::routing::{get, patch};
        use axum::{Json, Router};
        type Patches = Arc<std::sync::Mutex<Vec<(String, Value)>>>;
        let patches: Patches = Default::default();
        let app = Router::new()
            .route(
                "/api/v1/namespaces/gitlab/pods",
                get(move || async move {
                    tokio::time::sleep(delay).await;
                    Json(json!({"items": [{"metadata": {"name": "rbe-cache-0"}}]}))
                }),
            )
            .route(
                "/api/v1/namespaces/gitlab/pods/{name}",
                patch(
                    move |State(patches): State<Patches>,
                          UrlPath(name): UrlPath<String>,
                          Json(body): Json<Value>| async move {
                        if name == "rbe-cache-1" {
                            tokio::time::sleep(own_delay).await;
                        }
                        patches
                            .lock()
                            .unwrap()
                            .push((name, body["metadata"]["labels"]["role"].clone()));
                        Json(json!({}))
                    },
                ),
            )
            .with_state(patches.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let token = dir.join("token");
        std::fs::write(&token, "token").unwrap();
        let config = ElectionConfig {
            lease: "rbe-cache-leader".into(),
            namespace: "gitlab".into(),
            identity: "rbe-cache-1".into(),
            pod_selector: "app=rbe-cache".into(),
            label_key: "role".into(),
            label_value: "leader".into(),
            lease_duration: Duration::from_secs(15),
            renew_deadline: Duration::from_secs(10),
            retry_period: Duration::from_secs(2),
            handover_min_gap: 0,
        };
        (Elector::at(config, Kube::at(base, token)), patches)
    }

    #[tokio::test]
    async fn a_takeover_fences_the_old_leader_before_leading() {
        let dir = tempfile::tempdir().unwrap();
        let (elector, patches) = election_over(dir.path(), Duration::ZERO, Duration::ZERO).await;
        let (control, role) = rbe_core::role::Role::new(false);
        let took = elector
            .take_over(&control, Instant::now() + Duration::from_secs(5))
            .await;
        assert_eq!(took, Some(()));
        assert!(role.is_leader());
        assert_eq!(
            *patches.lock().unwrap(),
            vec![
                ("rbe-cache-0".to_string(), Value::Null),
                ("rbe-cache-1".to_string(), json!("leader")),
            ]
        );
    }

    #[tokio::test]
    async fn a_takeover_the_api_server_stalls_ends_at_the_deadline_without_leading() {
        let dir = tempfile::tempdir().unwrap();
        let (elector, patches) =
            election_over(dir.path(), Duration::from_secs(5), Duration::ZERO).await;
        let (control, role) = rbe_core::role::Role::new(false);
        let started = Instant::now();
        let took = elector
            .take_over(&control, started + Duration::from_millis(200))
            .await;
        assert_eq!(took, None);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!role.is_leader(), "the old leader was never fenced");
        assert!(patches.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_takeover_whose_own_label_stalls_ends_at_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let (elector, _) = election_over(dir.path(), Duration::ZERO, Duration::from_secs(5)).await;
        let (control, _) = rbe_core::role::Role::new(false);
        let started = Instant::now();
        let took = elector
            .take_over(&control, started + Duration::from_millis(300))
            .await;
        assert_eq!(took, None);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
