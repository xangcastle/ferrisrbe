//! The server's registry of connected workers and what it assigns to them.

use rbe_core::tenant::Tenant;
pub use rbe_core::worker_report::{
    ExecutionResult, FleetLoad, InputStats, OutputDirectory, OutputFile, OutputSymlink,
    PhaseTimestamps,
};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// One action handed to a worker.
#[derive(Debug, Clone)]
pub struct WorkAssignment {
    pub execution_id: String,
    pub action_digest: Option<String>,
    pub input_root_digest: Option<String>,
    pub command: Vec<String>,
    pub timeout: Duration,
    /// Output files the action must produce, relative to the working directory.
    pub output_files: Vec<String>,
    /// Output directories the action must produce, relative to the working directory.
    pub output_directories: Vec<String>,
    /// Working directory relative to the execroot; the execroot itself when `None`.
    pub working_directory: Option<String>,
    /// `Command.environment_variables`, in the order the client sent them.
    pub environment_variables: Vec<(String, String)>,
    pub network: NetworkPolicy,
    pub limits: ResourceLimits,
    /// `Action.do_not_cache`, echoed back by a worker whose execution a new
    /// leader adopts.
    pub do_not_cache: bool,
    /// The action's tenant, echoed back for the same reason.
    pub tenant: rbe_core::tenant::Tenant,
}

/// Network access an action asked for with the `Network` platform property.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum NetworkPolicy {
    /// No `Network` property: the worker's `FERRIS_WORKER_NETWORK` decides.
    #[default]
    WorkerDefault,
    /// `Network=off`: loopback only.
    Off,
    /// `Network=on`.
    On,
}

impl NetworkPolicy {
    /// The policy of a REAPI platform's `Network` property.
    ///
    /// # Errors
    ///
    /// For a `Network` value other than `on` or `off`.
    pub fn from_platform(properties: &[(String, String)]) -> Result<Self, String> {
        let mut policy = Self::WorkerDefault;
        for (name, value) in properties {
            if name == "Network" {
                policy = Self::parse(value)?;
            }
        }
        Ok(policy)
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "off" => Ok(Self::Off),
            "on" => Ok(Self::On),
            _ => Err(format!("unsupported Network {value:?}; supported: on, off")),
        }
    }
}

/// CPU and memory an action may use, from its `CPU` and `Memory` platform
/// properties; `0` is no limit of its own. A worker that runs actions in
/// cgroups applies them; one that does not ignores them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ResourceLimits {
    pub cpu_millicores: u32,
    pub memory_bytes: u64,
}

impl ResourceLimits {
    /// The limits of a REAPI platform.
    ///
    /// # Errors
    ///
    /// For a `CPU` or `Memory` value that is not a positive quantity.
    pub fn from_platform(properties: &[(String, String)]) -> Result<Self, String> {
        let mut limits = Self::default();
        for (name, value) in properties {
            match name.as_str() {
                "CPU" => limits.cpu_millicores = parse_cpu(value)?,
                "Memory" => limits.memory_bytes = parse_memory(value)?,
                _ => {}
            }
        }
        Ok(limits)
    }
}

/// Millicores of a `CPU` value: cores (`2`, `0.5`) or millicores (`500m`).
fn parse_cpu(value: &str) -> Result<u32, String> {
    let error =
        || format!("unsupported CPU {value:?}; cores such as 2 or 0.5, or millicores such as 500m");
    let millicores = match value.strip_suffix('m') {
        Some(millis) => millis.parse::<u32>().map_err(|_| error())?,
        None => {
            let cores: f64 = value.parse().map_err(|_| error())?;
            if !cores.is_finite() || cores <= 0.0 || cores > 1024.0 {
                return Err(error());
            }
            (cores * 1000.0).round() as u32
        }
    };
    if millicores < 10 {
        return Err(error());
    }
    Ok(millicores)
}

/// Bytes of a `Memory` value: bytes, or a number with a Kubernetes suffix
/// (`512Mi`, `4Gi`, `2G`).
fn parse_memory(value: &str) -> Result<u64, String> {
    const SUFFIXES: [(&str, u64); 8] = [
        ("Ki", 1 << 10),
        ("Mi", 1 << 20),
        ("Gi", 1 << 30),
        ("Ti", 1 << 40),
        ("k", 1_000),
        ("M", 1_000_000),
        ("G", 1_000_000_000),
        ("T", 1_000_000_000_000),
    ];
    let error =
        || format!("unsupported Memory {value:?}; bytes, or a quantity such as 512Mi or 4Gi");
    let (number, unit) = SUFFIXES
        .iter()
        .find_map(|(suffix, unit)| value.strip_suffix(suffix).map(|n| (n, *unit)))
        .unwrap_or((value, 1));
    let bytes = number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .ok_or_else(error)?;
    if bytes < 1 << 20 {
        return Err(error());
    }
    Ok(bytes)
}

/// A worker's report of its state, and of the result when it finishes.
#[derive(Debug, Clone)]
pub struct WorkerStatus {
    pub worker_id: String,
    pub state: WorkerState,
    pub execution_id: Option<String>,
    pub progress: Option<ProgressUpdate>,
    pub result: Option<ExecutionResult>,
}

/// Availability of a worker for new assignments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerState {
    Idle,
    Busy,
    Unhealthy,
    /// Finishing what it runs before shutting down; gets no new assignments.
    Draining,
}

/// Progress of a running execution.
#[derive(Debug, Clone)]
pub struct ProgressUpdate {
    pub stage: String,
    pub percent_complete: f32,
    pub message: String,
}

#[derive(Clone)]
pub struct AssignmentSender {
    pub sender: mpsc::Sender<WorkAssignment>,
}

/// What [`WorkerRegistry::register`] did with a registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registration {
    New,
    /// The id was registered by an earlier stream, now replaced.
    Replaced,
    /// The id is registered by a worker of another tenant.
    Refused,
}

/// Server-side registry of connected workers, keyed by worker id.
pub struct WorkerRegistry {
    workers: dashmap::DashMap<String, WorkerInfo>,
    /// Signalled when a slot may have opened: a worker registered, freed a
    /// slot or reported a heartbeat. Wakes [`WorkerRegistry::capacity_changed`].
    capacity: tokio::sync::Notify,
}

/// What the server knows about one connected worker.
///
/// A worker runs up to `capacity` executions at once; `running` holds the
/// ones assigned to it and not yet reported. `state` is `Busy` while any is
/// running and `Idle` otherwise, unless the worker is `Unhealthy` or
/// `Draining`.
#[derive(Debug, Clone)]
pub struct WorkerInfo {
    pub worker_id: String,
    pub worker_type: String,
    pub labels: Vec<String>,
    pub state: WorkerState,
    /// Executions the worker accepts at once, at least 1.
    pub capacity: usize,
    /// Execution ids assigned to the worker and not yet reported.
    pub running: Vec<String>,
    /// Time of the last status update received from the worker.
    pub last_heartbeat: Instant,
    /// Delivers assignments to the worker's stream.
    pub assignment_tx: mpsc::Sender<WorkAssignment>,
    /// The tenant the worker's credential binds it to: it receives that
    /// tenant's actions only. `None` for a worker of the platform, which
    /// receives everyone's.
    pub tenant: Option<Tenant>,
}

impl WorkerInfo {
    fn accepts_work(&self) -> bool {
        !matches!(self.state, WorkerState::Unhealthy | WorkerState::Draining)
    }

    fn has_free_slot(&self) -> bool {
        self.accepts_work() && self.running.len() < self.capacity.max(1)
    }

    fn refresh_state(&mut self) {
        if self.accepts_work() {
            self.state = if self.running.is_empty() {
                WorkerState::Idle
            } else {
                WorkerState::Busy
            };
        }
    }
}

/// JSON view of a worker for the API and the UI. `state` is the lowercase
/// [`WorkerState`] name.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WorkerView {
    pub worker_id: String,
    pub worker_type: String,
    pub labels: Vec<String>,
    pub state: String,
    /// The oldest running execution, if any.
    pub current_execution: Option<String>,
    pub running: usize,
    pub capacity: usize,
    pub heartbeat_age_secs: u64,
    /// The tenant the worker serves; absent for a worker of the platform.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
}

/// A worker chosen for an assignment and the channel to reach it.
#[derive(Clone)]
pub struct SelectedWorker {
    pub worker_id: String,
    pub assignment_tx: mpsc::Sender<WorkAssignment>,
}

impl WorkerRegistry {
    pub fn new() -> Self {
        Self {
            workers: dashmap::DashMap::new(),
            capacity: tokio::sync::Notify::new(),
        }
    }

    /// Returns once a slot may have opened since the last call; a change
    /// while nobody waits is kept for the next one.
    pub async fn capacity_changed(&self) {
        self.capacity.notified().await;
    }

    /// Registers `info`. A worker reconnecting before the server noticed
    /// its old stream died replaces its entry; an id held by a worker of
    /// another tenant is refused, so one credential cannot take over a
    /// worker it does not own.
    pub fn register(&self, info: WorkerInfo) -> Registration {
        use dashmap::mapref::entry::Entry;
        let outcome = match self.workers.entry(info.worker_id.clone()) {
            Entry::Occupied(held) if held.get().tenant != info.tenant => {
                warn!(
                    "Refusing worker {}: a worker of another tenant holds that id",
                    info.worker_id
                );
                return Registration::Refused;
            }
            Entry::Occupied(mut held) => {
                info!("Worker {} registered again on a new stream", info.worker_id);
                held.insert(info);
                Registration::Replaced
            }
            Entry::Vacant(vacant) => {
                info!("Registering worker: {}", info.worker_id);
                vacant.insert(info);
                Registration::New
            }
        };
        self.capacity.notify_one();
        outcome
    }

    /// Whether `worker_id` is registered by the stream that delivers its
    /// assignments through `stream`, and not by a later one.
    pub fn holds(&self, worker_id: &str, stream: &mpsc::Sender<WorkAssignment>) -> bool {
        self.workers
            .get(worker_id)
            .is_some_and(|w| w.assignment_tx.same_channel(stream))
    }

    /// Unregisters `worker_id` if `stream` still holds it, and returns
    /// whether it did: a stream a reconnection replaced leaves the new
    /// registration alone.
    pub fn unregister_stream(
        &self,
        worker_id: &str,
        stream: &mpsc::Sender<WorkAssignment>,
    ) -> bool {
        let removed = self
            .workers
            .remove_if(worker_id, |_, w| w.assignment_tx.same_channel(stream))
            .is_some();
        if removed {
            info!("Unregistering worker: {}", worker_id);
        }
        removed
    }

    /// Workers whose last heartbeat is older than `timeout`.
    pub fn silent_workers(&self, timeout: Duration) -> Vec<String> {
        self.workers
            .iter()
            .filter(|w| w.last_heartbeat.elapsed() > timeout)
            .map(|w| w.worker_id.clone())
            .collect()
    }

    pub fn unregister(&self, worker_id: &str) {
        info!("Unregistering worker: {}", worker_id);
        self.workers.remove(worker_id);
    }

    /// Serializable view of every registered worker, sorted by id.
    pub fn snapshot(&self) -> Vec<WorkerView> {
        let mut workers: Vec<WorkerView> = self
            .workers
            .iter()
            .map(|w| WorkerView {
                worker_id: w.worker_id.clone(),
                worker_type: w.worker_type.clone(),
                labels: w.labels.clone(),
                state: format!("{:?}", w.state).to_lowercase(),
                current_execution: w.running.first().cloned(),
                running: w.running.len(),
                capacity: w.capacity,
                heartbeat_age_secs: w.last_heartbeat.elapsed().as_secs(),
                tenant: w.tenant.as_ref().map(|t| t.as_str().to_string()),
            })
            .collect();
        workers.sort_by(|a, b| a.worker_id.cmp(&b.worker_id));
        workers
    }

    /// Whether any worker, of the platform or of a tenant, has a free slot.
    pub fn has_free_slot(&self) -> bool {
        self.workers
            .iter()
            .any(|entry| entry.value().has_free_slot())
    }

    /// The worker matching `requirements` with a free slot and the fewest
    /// running executions, the one that heard from the server least recently
    /// among equals, spreading load across the fleet.
    pub fn select_worker(&self, requirements: &WorkerRequirements) -> Option<SelectedWorker> {
        self.workers
            .iter()
            .filter(|entry| entry.value().has_free_slot() && requirements.matches(entry.value()))
            .min_by_key(|entry| (entry.value().running.len(), entry.value().last_heartbeat))
            .map(|entry| {
                let info = entry.value();
                debug!("Selected worker {} for assignment", info.worker_id);
                SelectedWorker {
                    worker_id: info.worker_id.clone(),
                    assignment_tx: info.assignment_tx.clone(),
                }
            })
    }

    /// Whether a connected worker that takes work matches `requirements`,
    /// busy or not.
    pub fn can_serve(&self, requirements: &WorkerRequirements) -> bool {
        self.workers.iter().any(|entry| {
            let worker = entry.value();
            worker.accepts_work() && requirements.matches(worker)
        })
    }

    /// Takes a slot of `worker_id` for `execution_id`.
    pub fn reserve(&self, worker_id: &str, execution_id: &str) {
        if let Some(mut entry) = self.workers.get_mut(worker_id) {
            entry.running.push(execution_id.to_string());
            entry.last_heartbeat = Instant::now();
            entry.refresh_state();
        }
    }

    /// Frees the slot `execution_id` held on `worker_id`.
    pub fn release(&self, worker_id: &str, execution_id: &str) {
        if let Some(mut entry) = self.workers.get_mut(worker_id) {
            entry.running.retain(|id| id != execution_id);
            entry.last_heartbeat = Instant::now();
            entry.refresh_state();
        }
        self.capacity.notify_one();
    }

    /// Stops assigning to `worker_id`, whose stream no longer accepts work.
    pub fn mark_unhealthy(&self, worker_id: &str) {
        if let Some(mut entry) = self.workers.get_mut(worker_id) {
            entry.state = WorkerState::Unhealthy;
        }
    }

    /// Stops assigning to `worker_id`, which finishes what it runs and then
    /// disconnects. Only a new registration undoes it.
    pub fn mark_draining(&self, worker_id: &str) {
        if let Some(mut entry) = self.workers.get_mut(worker_id) {
            entry.last_heartbeat = Instant::now();
            entry.state = WorkerState::Draining;
        }
    }

    /// Drains one worker of the platform that runs nothing, so its pod can
    /// be removed without losing work, and returns its id. A worker bound to
    /// a tenant is never picked: it runs on that tenant's hardware, not in
    /// the Deployment. The check and the drain happen under the worker's
    /// entry lock, which [`WorkerRegistry::reserve`] also takes, so no
    /// assignment slips in between.
    pub fn drain_one_idle(&self) -> Option<String> {
        let idle = |w: &WorkerInfo| w.tenant.is_none() && w.accepts_work() && w.running.is_empty();
        let mut candidates: Vec<String> = self
            .workers
            .iter()
            .filter(|w| idle(w))
            .map(|w| w.worker_id.clone())
            .collect();
        candidates.sort();
        candidates.into_iter().find(|id| {
            let Some(mut entry) = self.workers.get_mut(id) else {
                return false;
            };
            if !idle(&entry) {
                return false;
            }
            entry.state = WorkerState::Draining;
            true
        })
    }

    /// Takes a worker drained by [`Self::drain_one_idle`] back into service,
    /// for when its pod could not be marked for removal.
    pub fn undrain(&self, worker_id: &str) {
        if let Some(mut entry) = self.workers.get_mut(worker_id) {
            if entry.state == WorkerState::Draining {
                entry.state = WorkerState::Idle;
            }
        }
    }

    /// How many registered workers belong to the platform, i.e. are pods of
    /// the worker Deployment rather than bound to a tenant, not counting the
    /// ones draining: like the ReplicaSet, which already replaces a pod that
    /// is shutting down, the autoscaler must see the replacement still
    /// starting as missing, or it drains a healthy idle worker instead.
    pub fn platform_workers(&self) -> usize {
        self.workers
            .iter()
            .filter(|w| w.tenant.is_none() && w.state != WorkerState::Draining)
            .count()
    }

    /// Records a heartbeat: the worker is alive, and healthy unless it says
    /// otherwise. Its slots are the server's own accounting and do not change.
    /// A draining worker stays draining. Returns whether the worker is
    /// registered; one the reaper dropped is not.
    pub fn heartbeat(&self, worker_id: &str, healthy: bool) -> bool {
        let Some(mut entry) = self.workers.get_mut(worker_id) else {
            return false;
        };
        entry.last_heartbeat = Instant::now();
        if entry.state != WorkerState::Draining {
            entry.state = if healthy {
                WorkerState::Idle
            } else {
                WorkerState::Unhealthy
            };
            entry.refresh_state();
        }
        drop(entry);
        self.capacity.notify_one();
        true
    }

    /// Whether `worker_id` is registered.
    pub fn contains(&self, worker_id: &str) -> bool {
        self.workers.contains_key(worker_id)
    }

    /// The fleet's capacity and load right now. Unhealthy and draining
    /// workers get no new assignments, so they add no slots, but what they
    /// still run counts.
    pub fn load(&self) -> FleetLoad {
        let mut load = FleetLoad::default();
        for entry in self.workers.iter() {
            let worker = entry.value();
            load.running += worker.running.len();
            if worker.accepts_work() {
                load.workers += 1;
                load.slots += worker.capacity;
                load.free_slots += worker.capacity.saturating_sub(worker.running.len());
            }
        }
        load
    }

    #[cfg(test)]
    fn draining(&self) -> usize {
        self.workers
            .iter()
            .filter(|worker| worker.state == WorkerState::Draining)
            .count()
    }
}

impl Default for WorkerRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Constraints a worker must satisfy to receive an action. Empty
/// requirements match every worker.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WorkerRequirements {
    pub worker_type: Option<String>,
    pub labels: Vec<String>,
    /// The tenant of the action: a worker bound to another tenant may not
    /// run it.
    pub tenant: Tenant,
}

/// The worker `arch` label of a REAPI platform-lexicon `ISA` value.
const ISA_ARCH_LABELS: [(&str, &str); 2] = [("arm-a64", "arm64"), ("x86-64", "amd64")];

impl WorkerRequirements {
    /// The labels a worker needs to run an action with these REAPI platform
    /// properties: `OSFamily=<os>` requires `os=<os>`, each `ISA` value
    /// requires the matching `arch` label (`arm-a64` is `arm64`, `x86-64` is
    /// `amd64`), and `Pool=<pool>` requires `pool=<pool>`. `Priority` only
    /// orders the queue (see `QueuePriority::from_platform`) and `Network`
    /// only reaches the worker (see [`NetworkPolicy`]); neither requires
    /// anything. No properties match every worker.
    ///
    /// # Errors
    ///
    /// For any other property or `ISA` value: no worker could satisfy it, so
    /// the action is refused rather than left waiting forever.
    pub fn from_platform(properties: &[(String, String)]) -> Result<Self, String> {
        Self::from_platform_with(properties, &[])
    }

    /// [`Self::from_platform`], also accepting each property named in
    /// `extra`, which requires the worker label `<name>=<value>` verbatim
    /// (`CHROOT=false` requires `CHROOT=false`).
    ///
    /// # Errors
    ///
    /// For any property neither known nor in `extra`, and for an unknown
    /// `ISA` value.
    pub fn from_platform_with(
        properties: &[(String, String)],
        extra: &[String],
    ) -> Result<Self, String> {
        let mut labels = Vec::new();
        for (name, value) in properties {
            let label = match name.as_str() {
                "OSFamily" => format!("os={value}"),
                "ISA" => ISA_ARCH_LABELS
                    .iter()
                    .find(|(isa, _)| isa == value)
                    .map(|(_, arch)| format!("arch={arch}"))
                    .ok_or_else(|| {
                        format!("unsupported ISA {value:?}; supported: arm-a64, x86-64")
                    })?,
                "Pool" => format!("pool={value}"),
                "Priority" => continue,
                "Network" => {
                    NetworkPolicy::parse(value)?;
                    continue;
                }
                "CPU" => {
                    parse_cpu(value)?;
                    continue;
                }
                "Memory" => {
                    parse_memory(value)?;
                    continue;
                }
                other if extra.iter().any(|e| e == other) => format!("{name}={value}"),
                _ => {
                    let supported = [
                        "OSFamily", "ISA", "Pool", "Priority", "Network", "CPU", "Memory",
                    ]
                    .into_iter()
                    .chain(extra.iter().map(String::as_str))
                    .collect::<Vec<_>>()
                    .join(", ");
                    return Err(format!(
                        "unsupported platform property {name:?}; supported: {supported}"
                    ));
                }
            };
            if !labels.contains(&label) {
                labels.push(label);
            }
        }
        Ok(Self {
            worker_type: None,
            labels,
            tenant: Tenant::shared(),
        })
    }

    /// Whether `info` has the required type (if any) and every required
    /// label, and serves the action's tenant: a worker bound to a tenant
    /// runs only that tenant's actions, whatever labels it declares.
    pub fn matches(&self, info: &WorkerInfo) -> bool {
        self.worker_type
            .as_ref()
            .is_none_or(|required| &info.worker_type == required)
            && self.labels.iter().all(|label| info.labels.contains(label))
            && info
                .tenant
                .as_ref()
                .is_none_or(|bound| *bound == self.tenant)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect()
    }

    fn registered(registry: &WorkerRegistry, worker_id: &str, capacity: usize) {
        let (assignment_tx, _) = mpsc::channel(1);
        registry.register(WorkerInfo {
            worker_id: worker_id.to_string(),
            worker_type: "default".to_string(),
            labels: vec![],
            state: WorkerState::Idle,
            capacity,
            running: vec![],
            last_heartbeat: Instant::now(),
            assignment_tx,
            tenant: None,
        });
    }

    fn selected(registry: &WorkerRegistry) -> Option<String> {
        registry
            .select_worker(&WorkerRequirements::default())
            .map(|w| w.worker_id)
    }

    #[test]
    fn a_worker_bound_to_a_tenant_is_never_drained_nor_counted_as_a_pod() {
        let registry = WorkerRegistry::new();
        let (assignment_tx, _) = mpsc::channel(1);
        registry.register(WorkerInfo {
            worker_id: "a-acme-mac".to_string(),
            worker_type: "default".to_string(),
            labels: vec![],
            state: WorkerState::Idle,
            capacity: 1,
            running: vec![],
            last_heartbeat: Instant::now(),
            assignment_tx,
            tenant: Tenant::parse("acme"),
        });
        registered(&registry, "b-pod", 1);

        assert_eq!(registry.platform_workers(), 1);
        assert_eq!(registry.drain_one_idle().as_deref(), Some("b-pod"));
        assert_eq!(registry.drain_one_idle(), None);

        registry.undrain("b-pod");
        assert_eq!(selected(&registry).as_deref(), Some("b-pod"));
    }

    #[test]
    fn a_draining_worker_no_longer_counts_as_one_of_the_deployment_pods() {
        let registry = WorkerRegistry::new();
        for pod in ["pod-a", "pod-b", "pod-c"] {
            registered(&registry, pod, 1);
        }
        assert_eq!(registry.platform_workers(), 3);

        registry.mark_draining("pod-a");
        assert_eq!(registry.drain_one_idle().as_deref(), Some("pod-b"));
        assert_eq!(
            registry.platform_workers(),
            1,
            "pods that are shutting down hid the replacements still starting"
        );
    }

    #[test]
    fn draining_an_idle_worker_skips_busy_ones_and_stops_its_assignments() {
        let registry = WorkerRegistry::new();
        registered(&registry, "a-busy", 1);
        registered(&registry, "b-idle", 1);
        registry.reserve("a-busy", "exec-1");

        assert_eq!(registry.drain_one_idle().as_deref(), Some("b-idle"));
        assert_eq!(selected(&registry), None, "neither has a free slot now");
        assert_eq!(
            registry.drain_one_idle(),
            None,
            "the busy one is never drained"
        );

        registry.release("a-busy", "exec-1");
        assert_eq!(selected(&registry).as_deref(), Some("a-busy"));
    }

    #[test]
    fn a_worker_bound_to_a_tenant_runs_only_its_actions_whatever_its_labels() {
        let registry = WorkerRegistry::new();
        let (assignment_tx, _) = mpsc::channel(1);
        registry.register(WorkerInfo {
            worker_id: "acme-mac".to_string(),
            worker_type: "default".to_string(),
            labels: vec!["os=linux".to_string(), "pool=shared".to_string()],
            state: WorkerState::Idle,
            capacity: 4,
            running: vec![],
            last_heartbeat: Instant::now(),
            assignment_tx,
            tenant: Tenant::parse("acme"),
        });
        let for_tenant = |tenant: Option<&str>| {
            let mut requirements =
                WorkerRequirements::from_platform(&props(&[("Pool", "shared")])).unwrap();
            requirements.tenant = tenant.and_then(Tenant::parse).unwrap_or_default();
            registry.select_worker(&requirements).map(|w| w.worker_id)
        };
        assert_eq!(for_tenant(Some("acme")).as_deref(), Some("acme-mac"));
        assert_eq!(for_tenant(Some("globex")), None);
        assert_eq!(for_tenant(None), None, "nor the shared namespace");

        registered(&registry, "platform", 4);
        assert_eq!(selected(&registry).as_deref(), Some("platform"));
        let globex = WorkerRequirements {
            tenant: Tenant::parse("globex").unwrap(),
            ..Default::default()
        };
        assert_eq!(
            registry
                .select_worker(&globex)
                .map(|w| w.worker_id)
                .as_deref(),
            Some("platform"),
            "a worker of the platform runs every tenant's actions"
        );
    }

    #[test]
    fn pool_requires_its_label_and_priority_requires_nothing() {
        let requirements = WorkerRequirements::from_platform(&props(&[
            ("OSFamily", "linux"),
            ("Pool", "fast"),
            ("Priority", "critical"),
        ]))
        .unwrap();
        assert_eq!(requirements.labels, vec!["os=linux", "pool=fast"]);
    }

    #[test]
    fn the_load_counts_slots_of_healthy_workers_and_everything_running() {
        let registry = WorkerRegistry::new();
        registered(&registry, "a", 16);
        registered(&registry, "b", 16);
        registered(&registry, "sick", 8);
        registry.reserve("a", "exec-1");
        registry.reserve("a", "exec-2");
        registry.reserve("sick", "exec-3");
        registry.mark_unhealthy("sick");

        assert_eq!(
            registry.load(),
            FleetLoad {
                workers: 2,
                slots: 32,
                free_slots: 30,
                running: 3,
            }
        );
    }

    #[test]
    fn a_heartbeat_tells_whether_the_worker_is_still_registered() {
        let registry = WorkerRegistry::new();
        registered(&registry, "w", 1);
        assert!(registry.heartbeat("w", true));

        registry.unregister("w");
        assert!(!registry.heartbeat("w", true), "a reaped worker is unknown");
        assert!(
            registry.snapshot().is_empty(),
            "and the heartbeat does not bring it back"
        );
    }

    #[test]
    fn a_draining_worker_gets_no_work_and_a_heartbeat_does_not_undo_it() {
        let registry = WorkerRegistry::new();
        registered(&registry, "w", 4);
        registry.reserve("w", "exec-1");
        registry.mark_draining("w");
        registry.heartbeat("w", true);

        assert_eq!(selected(&registry), None);
        assert_eq!(registry.load().slots, 0);
        assert_eq!(registry.load().running, 1);
        assert_eq!(registry.draining(), 1);
        registry.release("w", "exec-1");
        assert_eq!(selected(&registry), None, "still draining once idle");
    }

    #[test]
    fn a_worker_takes_as_many_executions_as_its_capacity() {
        let registry = WorkerRegistry::new();
        registered(&registry, "w", 2);
        registry.reserve("w", "exec-1");
        assert_eq!(selected(&registry).as_deref(), Some("w"));
        registry.reserve("w", "exec-2");
        assert_eq!(selected(&registry), None, "both slots are taken");
        registry.release("w", "exec-1");
        assert_eq!(selected(&registry).as_deref(), Some("w"));
    }

    #[test]
    fn the_least_loaded_worker_is_chosen() {
        let registry = WorkerRegistry::new();
        registered(&registry, "busy", 4);
        registered(&registry, "free", 4);
        registry.reserve("busy", "exec-1");
        assert_eq!(selected(&registry).as_deref(), Some("free"));
    }

    #[test]
    fn an_unhealthy_worker_gets_nothing_until_a_healthy_heartbeat() {
        let registry = WorkerRegistry::new();
        registered(&registry, "w", 2);
        registry.mark_unhealthy("w");
        assert_eq!(selected(&registry), None);
        registry.heartbeat("w", true);
        assert_eq!(selected(&registry).as_deref(), Some("w"));
    }

    #[test]
    fn a_heartbeat_keeps_the_running_executions() {
        let registry = WorkerRegistry::new();
        registered(&registry, "w", 1);
        registry.reserve("w", "exec-1");
        registry.heartbeat("w", true);
        assert_eq!(selected(&registry), None, "the slot is still taken");
        assert_eq!(registry.snapshot()[0].state, "busy");
    }

    #[test]
    fn the_rbe_platform_requires_a_linux_arm64_worker() {
        let requirements =
            WorkerRequirements::from_platform(&props(&[("OSFamily", "linux"), ("ISA", "arm-a64")]))
                .unwrap();
        assert_eq!(requirements.labels, vec!["os=linux", "arch=arm64"]);
    }

    #[test]
    fn no_platform_matches_every_worker() {
        assert_eq!(
            WorkerRequirements::from_platform(&[]).unwrap(),
            WorkerRequirements::default()
        );
    }

    #[test]
    fn unknown_properties_and_isa_values_are_refused() {
        assert!(WorkerRequirements::from_platform(&props(&[("container-image", "x")])).is_err());
        assert!(WorkerRequirements::from_platform(&props(&[("ISA", "rv64g")])).is_err());
        assert!(WorkerRequirements::from_platform(&props(&[("Network", "maybe")])).is_err());
    }

    #[test]
    fn an_extra_property_requires_its_verbatim_label() {
        let matrix = props(&[("OSFamily", "linux"), ("CHROOT", "false")]);
        let extra = ["CHROOT".to_string()];
        let requirements = WorkerRequirements::from_platform_with(&matrix, &extra).unwrap();
        assert_eq!(requirements.labels, vec!["os=linux", "CHROOT=false"]);

        let error = WorkerRequirements::from_platform(&matrix).unwrap_err();
        assert!(error.contains("\"CHROOT\""), "{error}");
        let error =
            WorkerRequirements::from_platform_with(&props(&[("dockerNetwork", "off")]), &extra)
                .unwrap_err();
        assert!(error.ends_with("Network, CPU, Memory, CHROOT"), "{error}");
    }

    #[test]
    fn the_network_property_reaches_the_worker_without_requiring_a_label() {
        let off = props(&[("OSFamily", "linux"), ("Network", "off")]);
        assert_eq!(
            WorkerRequirements::from_platform(&off).unwrap().labels,
            vec!["os=linux"]
        );
        assert_eq!(NetworkPolicy::from_platform(&off), Ok(NetworkPolicy::Off));
        assert_eq!(
            NetworkPolicy::from_platform(&props(&[("Network", "on")])),
            Ok(NetworkPolicy::On)
        );
        assert_eq!(
            NetworkPolicy::from_platform(&[]),
            Ok(NetworkPolicy::WorkerDefault)
        );
    }

    #[test]
    fn cpu_and_memory_limits_come_from_the_platform() {
        let limits = props(&[("OSFamily", "linux"), ("CPU", "1.5"), ("Memory", "4Gi")]);
        assert_eq!(
            WorkerRequirements::from_platform(&limits).unwrap().labels,
            vec!["os=linux"]
        );
        assert_eq!(
            ResourceLimits::from_platform(&limits),
            Ok(ResourceLimits {
                cpu_millicores: 1500,
                memory_bytes: 4 << 30,
            })
        );
        assert_eq!(
            ResourceLimits::from_platform(&[]),
            Ok(ResourceLimits::default())
        );
        assert_eq!(parse_cpu("2"), Ok(2000));
        assert_eq!(parse_cpu("500m"), Ok(500));
        assert_eq!(parse_memory("512Mi"), Ok(512 << 20));
        assert_eq!(parse_memory("2G"), Ok(2_000_000_000));
        assert_eq!(parse_memory("1073741824"), Ok(1 << 30));
        for bad in ["0", "-1", "abc", "1m", "NaN", "inf"] {
            assert!(parse_cpu(bad).is_err(), "CPU {bad}");
        }
        for bad in ["0", "1Ki", "4GB", "-4Gi", "lots", "99999999999Ti"] {
            assert!(parse_memory(bad).is_err(), "Memory {bad}");
        }
        assert!(WorkerRequirements::from_platform(&props(&[("Memory", "lots")])).is_err());
    }

    fn worker_of(
        worker_id: &str,
        tenant: Option<Tenant>,
    ) -> (WorkerInfo, mpsc::Sender<WorkAssignment>) {
        let (assignment_tx, _) = mpsc::channel(1);
        let info = WorkerInfo {
            worker_id: worker_id.to_string(),
            worker_type: "default".to_string(),
            labels: vec![],
            state: WorkerState::Idle,
            capacity: 1,
            running: vec![],
            last_heartbeat: Instant::now(),
            assignment_tx: assignment_tx.clone(),
            tenant,
        };
        (info, assignment_tx)
    }

    #[test]
    fn a_worker_id_held_by_another_tenant_cannot_be_registered() {
        let registry = WorkerRegistry::new();
        let (acme, acme_stream) = worker_of("w", Tenant::parse("acme"));
        assert_eq!(registry.register(acme), Registration::New);

        let (globex, _) = worker_of("w", Tenant::parse("globex"));
        assert_eq!(registry.register(globex), Registration::Refused);
        let (platform, _) = worker_of("w", None);
        assert_eq!(registry.register(platform), Registration::Refused);
        assert!(registry.holds("w", &acme_stream));
    }

    #[test]
    fn only_the_stream_holding_a_worker_unregisters_it() {
        let registry = WorkerRegistry::new();
        let (first, first_stream) = worker_of("w", None);
        assert_eq!(registry.register(first), Registration::New);
        let (second, second_stream) = worker_of("w", None);
        assert_eq!(registry.register(second), Registration::Replaced);

        assert!(!registry.holds("w", &first_stream));
        assert!(!registry.unregister_stream("w", &first_stream));
        assert!(registry.holds("w", &second_stream));
        assert!(registry.unregister_stream("w", &second_stream));
        assert!(!registry.contains("w"));
    }
}
