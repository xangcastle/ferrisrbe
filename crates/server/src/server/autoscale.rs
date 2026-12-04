//! Worker autoscaler, enabled by `FERRIS_AUTOSCALE_DEPLOYMENT`.
//!
//! The leader sizes the worker Deployment from its own scheduler queue and
//! worker registry, every `FERRIS_AUTOSCALE_INTERVAL_MS`: it wants
//! `ceil((queued + running) / FERRIS_AUTOSCALE_SLOTS_PER_WORKER)` workers,
//! between `FERRIS_AUTOSCALE_MIN_WORKERS` and `FERRIS_AUTOSCALE_MAX_WORKERS`, and at
//! least one while anything is queued.
//!
//! It scales up at once. It scales down one pod at a time once the target has
//! stayed lower for `FERRIS_AUTOSCALE_SCALE_DOWN_SECS`, or for
//! `FERRIS_AUTOSCALE_BURST_SCALE_DOWN_SECS` while the pool has more than
//! `FERRIS_AUTOSCALE_BASE_WORKERS`, so the workers a burst adds leave sooner than
//! the ones that keep the next build warm: a pod that never
//! registered goes first, which the ReplicaSet already prefers; otherwise a
//! worker that runs nothing is drained and its pod gets the lowest
//! `pod-deletion-cost`, so the ReplicaSet removes exactly that pod and no
//! running action is lost. The worker id is the pod name (`HOSTNAME`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use tracing::{info, warn};

use rbe_core::role::Role;
use rbe_execution::scheduler::MultiLevelScheduler;
use rbe_fleet::WorkerRegistry;
use rbe_kube::Kube;
use rbe_metrics::Metrics;

const DELETION_COST_ANNOTATION: &str = "controller.kubernetes.io/pod-deletion-cost";

/// Autoscaler settings, from the environment.
#[derive(Debug, Clone)]
pub struct AutoscaleConfig {
    pub namespace: String,
    pub deployment: String,
    pub min_workers: usize,
    pub max_workers: usize,
    pub slots_per_worker: usize,
    pub scale_down_after: Duration,
    /// Workers above this many use `burst_scale_down_after`.
    pub base_workers: usize,
    pub burst_scale_down_after: Duration,
    pub interval: Duration,
}

impl AutoscaleConfig {
    /// `None` unless `FERRIS_AUTOSCALE_DEPLOYMENT` names the worker Deployment.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let Some(deployment) = rbe_core::env::non_empty("FERRIS_AUTOSCALE_DEPLOYMENT") else {
            return Ok(None);
        };
        let namespace = rbe_kube::namespace()?;
        let number = rbe_core::env::checked_or::<u64>;
        let max_workers = number("FERRIS_AUTOSCALE_MAX_WORKERS", 5)?;
        let scale_down_secs = number("FERRIS_AUTOSCALE_SCALE_DOWN_SECS", 180)?;
        Ok(Some(Self {
            namespace,
            deployment,
            min_workers: number("FERRIS_AUTOSCALE_MIN_WORKERS", 0)? as usize,
            max_workers: max_workers as usize,
            slots_per_worker: number("FERRIS_AUTOSCALE_SLOTS_PER_WORKER", 16)?.max(1) as usize,
            scale_down_after: Duration::from_secs(scale_down_secs),
            base_workers: number("FERRIS_AUTOSCALE_BASE_WORKERS", max_workers)? as usize,
            burst_scale_down_after: Duration::from_secs(number(
                "FERRIS_AUTOSCALE_BURST_SCALE_DOWN_SECS",
                scale_down_secs,
            )?),
            interval: Duration::from_millis(number("FERRIS_AUTOSCALE_INTERVAL_MS", 2000)?),
        }))
    }

    /// Workers for `queued` actions waiting and `running` ones assigned.
    pub fn target(&self, queued: usize, running: usize) -> usize {
        let wanted = (queued + running).div_ceil(self.slots_per_worker);
        let wanted = if queued > 0 { wanted.max(1) } else { wanted };
        wanted.clamp(self.min_workers, self.max_workers.max(self.min_workers))
    }

    /// How long the target must stay below `replicas` before one pod goes.
    pub fn scale_down_delay(&self, replicas: usize) -> Duration {
        if replicas > self.base_workers {
            self.burst_scale_down_after
        } else {
            self.scale_down_after
        }
    }
}

/// One step of the autoscaler.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Hold,
    /// Set the Deployment to this many replicas.
    ScaleUp(usize),
    /// Remove one pod: a pod that never registered if there is one, else an
    /// idle worker's.
    RemoveOne {
        unregistered: bool,
    },
}

/// Remembers since when the target has stayed below the replicas.
#[derive(Debug, Default)]
pub struct Decider {
    lower_since: Option<Instant>,
}

impl Decider {
    pub fn step(
        &mut self,
        config: &AutoscaleConfig,
        target: usize,
        replicas: usize,
        registered: usize,
        now: Instant,
    ) -> Step {
        if target > replicas {
            self.lower_since = None;
            return Step::ScaleUp(target);
        }
        if target == replicas {
            self.lower_since = None;
            return Step::Hold;
        }
        let since = *self.lower_since.get_or_insert(now);
        if now.duration_since(since) < config.scale_down_delay(replicas) {
            return Step::Hold;
        }
        Step::RemoveOne {
            unregistered: registered < replicas,
        }
    }
}

/// The Deployment the autoscaler sizes.
pub(crate) trait Fleet {
    async fn replicas(&self) -> anyhow::Result<usize>;
    async fn set_replicas(&self, replicas: usize) -> anyhow::Result<()>;
    /// Makes `pod` the one the ReplicaSet removes next.
    async fn remove_next(&self, pod: &str) -> anyhow::Result<()>;
}

/// The worker Deployment, through the Kubernetes API.
pub struct KubeFleet {
    kube: Kube,
    namespace: String,
    deployment: String,
}

impl KubeFleet {
    pub fn new(config: &AutoscaleConfig) -> anyhow::Result<Self> {
        Ok(Self {
            kube: Kube::in_cluster()?,
            namespace: config.namespace.clone(),
            deployment: config.deployment.clone(),
        })
    }

    fn scale_path(&self) -> String {
        format!(
            "/apis/apps/v1/namespaces/{}/deployments/{}/scale",
            self.namespace, self.deployment
        )
    }

    async fn patch(&self, path: &str, patch: Value) -> anyhow::Result<()> {
        let (status, body) = self
            .kube
            .call(
                Method::PATCH,
                path,
                Some(("application/merge-patch+json", patch)),
            )
            .await?;
        anyhow::ensure!(status.is_success(), "PATCH {path}: {status} {body}");
        Ok(())
    }
}

impl Fleet for KubeFleet {
    async fn replicas(&self) -> anyhow::Result<usize> {
        let path = self.scale_path();
        let (status, scale) = self.kube.call(Method::GET, &path, None).await?;
        anyhow::ensure!(status == StatusCode::OK, "GET {path}: {status} {scale}");
        Ok(scale["spec"]["replicas"].as_u64().unwrap_or(0) as usize)
    }

    async fn set_replicas(&self, replicas: usize) -> anyhow::Result<()> {
        self.patch(&self.scale_path(), json!({"spec": {"replicas": replicas}}))
            .await
    }

    async fn remove_next(&self, pod: &str) -> anyhow::Result<()> {
        let path = format!("/api/v1/namespaces/{}/pods/{pod}", self.namespace);
        self.patch(
            &path,
            json!({"metadata": {"annotations": {DELETION_COST_ANNOTATION: i32::MIN.to_string()}}}),
        )
        .await
    }
}

/// Sizes the worker Deployment while this replica leads; a deposed leader
/// exits, so the loop never has to stop.
pub(crate) async fn run<F: Fleet>(
    config: AutoscaleConfig,
    fleet: F,
    role: Role,
    scheduler: Arc<MultiLevelScheduler>,
    registry: Arc<WorkerRegistry>,
    metrics: Arc<Metrics>,
) {
    role.led().await;
    info!(
        "autoscaler sizing deployment {}/{}: {}-{} workers of {} slots, scale down after {:?} ({:?} above {} workers)",
        config.namespace,
        config.deployment,
        config.min_workers,
        config.max_workers,
        config.slots_per_worker,
        config.scale_down_after,
        config.burst_scale_down_after,
        config.base_workers
    );
    let mut decider = Decider::default();
    let mut pending = None;
    let mut interval = tokio::time::interval(config.interval);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let queued = scheduler.queued_len();
        let load = registry.load();
        let target = config.target(queued, load.running);
        metrics.record_autoscale_target(target);
        let replicas = match fleet.replicas().await {
            Ok(replicas) => replicas,
            Err(e) => {
                warn!("autoscaler: reading the worker deployment: {e:#}");
                continue;
            }
        };
        let registered = registry.platform_workers();
        if let Err(e) = apply(
            decider.step(&config, target, replicas, registered, Instant::now()),
            replicas,
            &fleet,
            &registry,
            (queued, load.running),
            &mut pending,
        )
        .await
        {
            warn!("autoscaler: {e:#}");
        }
    }
}

/// A drained worker whose pod is marked for removal, and the replicas the
/// Deployment was being set to when that failed.
type PendingRemoval = Option<(String, usize)>;

/// Applies one step. Removing an idle worker drains it, marks its pod and
/// lowers the replicas; when marking fails the worker goes back into
/// service, and when lowering fails it stays drained and in `pending`, so
/// the next removal retries with that same pod instead of marking another.
/// A marked pod never takes work again: the ReplicaSet could pick it while
/// it runs an action.
async fn apply<F: Fleet>(
    step: Step,
    replicas: usize,
    fleet: &F,
    registry: &WorkerRegistry,
    (queued, running): (usize, usize),
    pending: &mut PendingRemoval,
) -> anyhow::Result<()> {
    match step {
        Step::Hold => Ok(()),
        Step::ScaleUp(target) => {
            info!(
                "autoscaler: {replicas} -> {target} workers (queued={queued}, running={running})"
            );
            fleet.set_replicas(target).await
        }
        Step::RemoveOne { unregistered: true } => {
            info!(
                "autoscaler: {replicas} -> {} workers, removing a pod that never registered",
                replicas - 1
            );
            fleet.set_replicas(replicas - 1).await
        }
        Step::RemoveOne {
            unregistered: false,
        } => {
            let worker = match pending.take() {
                Some((_, wanted)) if replicas <= wanted => return Ok(()),
                Some((worker, _)) if registry.contains(&worker) => worker,
                _ => {
                    let Some(worker) = registry.drain_one_idle() else {
                        return Ok(());
                    };
                    if let Err(e) = fleet.remove_next(&worker).await {
                        registry.undrain(&worker);
                        return Err(e);
                    }
                    worker
                }
            };
            info!(
                "autoscaler: {replicas} -> {} workers, drained idle worker {worker}",
                replicas - 1
            );
            if let Err(e) = fleet.set_replicas(replicas - 1).await {
                *pending = Some((worker, replicas - 1));
                return Err(e);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> AutoscaleConfig {
        AutoscaleConfig {
            namespace: "ns".into(),
            deployment: "rbe-worker".into(),
            min_workers: 0,
            max_workers: 5,
            slots_per_worker: 16,
            scale_down_after: Duration::from_secs(180),
            base_workers: 5,
            burst_scale_down_after: Duration::from_secs(180),
            interval: Duration::from_secs(2),
        }
    }

    #[test]
    fn the_target_covers_queued_and_running_actions_within_bounds() {
        let config = config();
        assert_eq!(config.target(0, 0), 0);
        assert_eq!(config.target(1, 0), 1);
        assert_eq!(config.target(0, 16), 1);
        assert_eq!(config.target(1, 16), 2);
        assert_eq!(config.target(500, 0), 5);
        let floor = AutoscaleConfig {
            min_workers: 1,
            ..config
        };
        assert_eq!(floor.target(0, 0), 1);
    }

    #[test]
    fn it_scales_up_at_once_and_down_only_after_the_delay() {
        let config = config();
        let mut decider = Decider::default();
        let start = Instant::now();
        assert_eq!(decider.step(&config, 2, 0, 0, start), Step::ScaleUp(2));
        assert_eq!(decider.step(&config, 0, 2, 2, start), Step::Hold);
        let later = start + Duration::from_secs(179);
        assert_eq!(decider.step(&config, 0, 2, 2, later), Step::Hold);
        let after = start + Duration::from_secs(180);
        assert_eq!(
            decider.step(&config, 0, 2, 2, after),
            Step::RemoveOne {
                unregistered: false
            }
        );
    }

    #[test]
    fn demand_returning_resets_the_scale_down_delay() {
        let config = config();
        let mut decider = Decider::default();
        let start = Instant::now();
        assert_eq!(decider.step(&config, 0, 1, 1, start), Step::Hold);
        assert_eq!(
            decider.step(&config, 1, 1, 1, start + Duration::from_secs(100)),
            Step::Hold
        );
        assert_eq!(
            decider.step(&config, 0, 1, 1, start + Duration::from_secs(200)),
            Step::Hold
        );
    }

    #[test]
    fn burst_workers_leave_after_their_shorter_delay_and_the_base_after_the_usual_one() {
        let config = AutoscaleConfig {
            max_workers: 8,
            burst_scale_down_after: Duration::from_secs(60),
            ..config()
        };
        let idle = Step::RemoveOne {
            unregistered: false,
        };
        let mut decider = Decider::default();
        let start = Instant::now();
        assert_eq!(decider.step(&config, 1, 8, 8, start), Step::Hold);
        let burst = start + Duration::from_secs(60);
        assert_eq!(decider.step(&config, 1, 8, 8, burst), idle);
        assert_eq!(decider.step(&config, 1, 6, 6, burst), idle);
        assert_eq!(decider.step(&config, 1, 5, 5, burst), Step::Hold);
        let base = start + Duration::from_secs(180);
        assert_eq!(decider.step(&config, 1, 5, 5, base), idle);
    }

    /// A Deployment whose calls fail while `fail_marking` or
    /// `fail_scaling` is set, recording the pods marked and the replicas set.
    #[derive(Default)]
    struct FakeFleet {
        fail_marking: std::sync::atomic::AtomicBool,
        fail_scaling: std::sync::atomic::AtomicBool,
        marked: parking_lot::Mutex<Vec<String>>,
        scaled: parking_lot::Mutex<Vec<usize>>,
    }

    impl Fleet for FakeFleet {
        async fn replicas(&self) -> anyhow::Result<usize> {
            unreachable!()
        }

        async fn set_replicas(&self, replicas: usize) -> anyhow::Result<()> {
            anyhow::ensure!(
                !self.fail_scaling.load(std::sync::atomic::Ordering::SeqCst),
                "scale failed"
            );
            self.scaled.lock().push(replicas);
            Ok(())
        }

        async fn remove_next(&self, pod: &str) -> anyhow::Result<()> {
            anyhow::ensure!(
                !self.fail_marking.load(std::sync::atomic::Ordering::SeqCst),
                "mark failed"
            );
            self.marked.lock().push(pod.to_string());
            Ok(())
        }
    }

    fn registry_of(workers: &[&str]) -> WorkerRegistry {
        let registry = WorkerRegistry::new();
        for id in workers {
            let (assignment_tx, assignments) = tokio::sync::mpsc::channel(1);
            std::mem::forget(assignments);
            registry.register(rbe_fleet::WorkerInfo {
                worker_id: id.to_string(),
                worker_type: "default".to_string(),
                labels: vec![],
                state: rbe_fleet::WorkerState::Idle,
                capacity: 1,
                running: vec![],
                last_heartbeat: Instant::now(),
                assignment_tx,
                tenant: None,
            });
        }
        registry
    }

    const REMOVE_IDLE: Step = Step::RemoveOne {
        unregistered: false,
    };

    #[tokio::test]
    async fn a_worker_whose_pod_could_not_be_marked_goes_back_into_service() {
        let fleet = FakeFleet::default();
        fleet
            .fail_marking
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let registry = registry_of(&["w1"]);
        let mut pending = None;

        assert!(
            apply(REMOVE_IDLE, 3, &fleet, &registry, (0, 0), &mut pending)
                .await
                .is_err()
        );

        assert_eq!(registry.load().workers, 1, "w1 accepts work again");
        assert!(pending.is_none());
        assert!(fleet.scaled.lock().is_empty());
    }

    #[tokio::test]
    async fn a_failed_scale_down_retries_with_the_pod_it_already_marked() {
        let fleet = FakeFleet::default();
        fleet
            .fail_scaling
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let registry = registry_of(&["w1", "w2"]);
        let mut pending = None;

        assert!(
            apply(REMOVE_IDLE, 3, &fleet, &registry, (0, 0), &mut pending)
                .await
                .is_err()
        );
        assert_eq!(pending, Some(("w1".to_string(), 2)));
        assert_eq!(registry.load().workers, 1, "w1 stays drained");

        fleet
            .fail_scaling
            .store(false, std::sync::atomic::Ordering::SeqCst);
        apply(REMOVE_IDLE, 3, &fleet, &registry, (0, 0), &mut pending)
            .await
            .unwrap();
        assert_eq!(*fleet.marked.lock(), vec!["w1".to_string()], "w2 untouched");
        assert_eq!(*fleet.scaled.lock(), vec![2]);
        assert_eq!(registry.load().workers, 1, "w2 still serves");
        assert!(pending.is_none());
    }

    #[tokio::test]
    async fn a_scale_down_that_took_effect_despite_the_error_is_not_repeated() {
        let fleet = FakeFleet::default();
        let registry = registry_of(&["w1", "w2"]);
        let mut pending = Some(("w1".to_string(), 2));

        apply(REMOVE_IDLE, 2, &fleet, &registry, (0, 0), &mut pending)
            .await
            .unwrap();

        assert!(fleet.scaled.lock().is_empty());
        assert!(fleet.marked.lock().is_empty());
        assert!(pending.is_none());
    }

    #[test]
    fn a_pod_that_never_registered_goes_first() {
        let config = config();
        let mut decider = Decider::default();
        let start = Instant::now();
        decider.step(&config, 0, 2, 1, start);
        assert_eq!(
            decider.step(&config, 0, 2, 1, start + Duration::from_secs(180)),
            Step::RemoveOne { unregistered: true }
        );
    }
}
