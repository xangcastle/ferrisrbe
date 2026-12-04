//! Priority queues for executable actions, fair across the tenants and,
//! within a tenant, across the invocations that queue them, with
//! de-duplication of identical actions already in flight.

use crate::state_machine::{ExecutionStateMachine, OperationId};
use dashmap::{mapref::entry::Entry, DashMap};
use parking_lot::Mutex;
use rbe_core::tenant::{Tenant, TenantCaps};
use rbe_core::types::{AtomicInstant, DigestInfo, Result};
use rbe_fleet::{NetworkPolicy, ResourceLimits, WorkerRequirements};
use rbe_proto::build::bazel::remote::execution::v2::RequestMetadata;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::{debug, warn};

/// Each 100 points of `ExecutionPolicy.priority` halve an invocation's share
/// of the workers against one with the lower value.
const PRIORITY_DOUBLING: f64 = 100.0;

/// The operation that owns an in-flight digest and when it was admitted.
#[derive(Debug, Clone)]
struct InFlightEntry {
    operation_id: OperationId,
    inserted_at: Instant,
    /// The invocation counted as running it while it is out of the queues.
    invocation: Arc<str>,
    /// The tenant counted as running it, likewise.
    tenant: Tenant,
    dispatched: bool,
}

/// Actions out of the queues and not finished, per invocation and per
/// tenant, which the queues serve the least served first.
#[derive(Debug, Default)]
struct Running {
    by_invocation: HashMap<Arc<str>, usize>,
    by_tenant: HashMap<Tenant, usize>,
}

impl Running {
    fn add(&mut self, tenant: &Tenant, invocation: &Arc<str>) {
        *self.by_invocation.entry(invocation.clone()).or_default() += 1;
        *self.by_tenant.entry(tenant.clone()).or_default() += 1;
    }

    fn remove(&mut self, tenant: &Tenant, invocation: &Arc<str>) {
        fn decrement<K: std::hash::Hash + Eq>(map: &mut HashMap<K, usize>, key: &K) {
            if let Some(count) = map.get_mut(key) {
                *count -= 1;
                if *count == 0 {
                    map.remove(key);
                }
            }
        }
        decrement(&mut self.by_invocation, invocation);
        decrement(&mut self.by_tenant, tenant);
    }

    fn invocation(&self, invocation: &str) -> usize {
        self.by_invocation.get(invocation).copied().unwrap_or(0)
    }

    fn tenant(&self, tenant: &Tenant) -> usize {
        self.by_tenant.get(tenant).copied().unwrap_or(0)
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.by_invocation.is_empty() && self.by_tenant.is_empty()
    }
}

/// The invocation an action belongs to for fair scheduling: the
/// `tool_invocation_id` of the `Execute` that queued it, or `""` without one.
fn invocation_of(action: &ExecutableAction) -> Arc<str> {
    Arc::from(
        action
            .metadata
            .as_ref()
            .map_or("", |m| m.tool_invocation_id.as_str()),
    )
}

/// The actions one invocation has waiting in a queue, and when the
/// invocation started waiting there, which breaks ties between invocations.
struct InvocationQueue {
    items: VecDeque<QueueItem>,
    since: u64,
}

/// One tenant's actions in a scheduling class, served fairly across its
/// invocations: the next action comes from the invocation with the lowest
/// `(running + 1) * 2^(priority / 100)`, where `running` counts its actions
/// out of the queues and `priority` is the `ExecutionPolicy.priority` of its
/// first queued action (lower runs sooner, as in REAPI). Equal scores go to
/// the invocation waiting longest; within an invocation, actions keep their
/// order. A single invocation is served first in, first out.
#[derive(Default)]
struct InvocationQueues {
    invocations: HashMap<Arc<str>, InvocationQueue>,
    len: usize,
    next_since: u64,
}

impl InvocationQueues {
    fn push(&mut self, item: QueueItem, front: bool) {
        let key = invocation_of(&item.action);
        let since = self.next_since;
        let queue = self
            .invocations
            .entry(key)
            .or_insert_with(|| InvocationQueue {
                items: VecDeque::new(),
                since,
            });
        if queue.items.is_empty() {
            queue.since = since;
            self.next_since += 1;
        }
        if front {
            queue.items.push_front(item);
        } else {
            queue.items.push_back(item);
        }
        self.len += 1;
    }

    fn pop(&mut self, running: &Running) -> Option<QueueItem> {
        let score = |key: &Arc<str>, queue: &InvocationQueue| {
            let priority = queue
                .items
                .front()
                .map_or(0, |i| i.action.execution_priority);
            let running = running.invocation(key) as f64;
            (running + 1.0) * 2f64.powf(f64::from(priority) / PRIORITY_DOUBLING)
        };
        let key = self
            .invocations
            .iter()
            .min_by(|(ka, a), (kb, b)| {
                score(ka, a)
                    .total_cmp(&score(kb, b))
                    .then(a.since.cmp(&b.since))
            })
            .map(|(key, _)| key.clone())?;
        let queue = self.invocations.get_mut(&key)?;
        let item = queue.items.pop_front()?;
        if queue.items.is_empty() {
            self.invocations.remove(&key);
        }
        self.len -= 1;
        Some(item)
    }

    fn len(&self) -> usize {
        self.len
    }

    /// Takes out every item `remove` selects, keeping the order of the rest.
    fn drain_where(&mut self, mut remove: impl FnMut(&QueueItem) -> bool) -> Vec<QueueItem> {
        let mut removed = Vec::new();
        self.invocations.retain(|_, queue| {
            let (gone, kept): (VecDeque<QueueItem>, VecDeque<QueueItem>) =
                queue.items.drain(..).partition(|item| remove(item));
            removed.extend(gone);
            queue.items = kept;
            !queue.items.is_empty()
        });
        self.len -= removed.len();
        removed
    }
}

/// One scheduling class, served fairly across tenants first: the next
/// action comes from the tenant with the fewest actions running, the one
/// waiting longest among equals, and within it as [`InvocationQueues`]
/// picks. A tenant at its cap ([`TenantCaps`]) is skipped until one of its
/// actions finishes. A tenant with many parallel builds gets one share of the workers,
/// not one per build. Without tenancy every action is of the shared tenant
/// and this is [`InvocationQueues`] alone.
#[derive(Default)]
struct FairQueue {
    tenants: HashMap<Tenant, TenantQueue>,
    len: usize,
    next_since: u64,
}

struct TenantQueue {
    queues: InvocationQueues,
    since: u64,
}

impl FairQueue {
    fn push(&mut self, item: QueueItem, front: bool) {
        let since = self.next_since;
        let tenant = self
            .tenants
            .entry(item.action.tenant.clone())
            .or_insert_with(|| TenantQueue {
                queues: InvocationQueues::default(),
                since,
            });
        if tenant.queues.len() == 0 {
            tenant.since = since;
            self.next_since += 1;
        }
        tenant.queues.push(item, front);
        self.len += 1;
    }

    fn pop(&mut self, running: &Running, caps: &TenantCaps) -> Option<QueueItem> {
        let key = self
            .tenants
            .iter()
            .filter(|(tenant, _)| {
                caps.cap(tenant)
                    .is_none_or(|cap| running.tenant(tenant) < cap)
            })
            .min_by(|(ta, a), (tb, b)| {
                running
                    .tenant(ta)
                    .cmp(&running.tenant(tb))
                    .then(a.since.cmp(&b.since))
            })
            .map(|(key, _)| key.clone())?;
        let tenant = self.tenants.get_mut(&key)?;
        let item = tenant.queues.pop(running)?;
        if tenant.queues.len() == 0 {
            self.tenants.remove(&key);
        }
        self.len -= 1;
        Some(item)
    }

    fn len(&self) -> usize {
        self.len
    }

    /// Takes out every item `remove` selects, keeping the order of the rest.
    fn drain_where(&mut self, mut remove: impl FnMut(&QueueItem) -> bool) -> Vec<QueueItem> {
        let mut removed = Vec::new();
        self.tenants.retain(|_, tenant| {
            removed.extend(tenant.queues.drain_where(&mut remove));
            tenant.queues.len() > 0
        });
        self.len -= removed.len();
        removed
    }
}

/// How [`MultiLevelScheduler::adopt`] admitted a running action.
pub enum Adoption {
    /// No operation had the digest: the action's own is now in flight.
    New,
    /// An operation was queued for the digest; it now runs as the adopted
    /// execution.
    Queued(Box<ExecutableAction>, Arc<ExecutionStateMachine>),
    /// Another worker already runs the digest; the adopted execution is
    /// left alone.
    Running,
}

/// Scheduling class of an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueuePriority {
    /// Served before every other queue: actions the client marks as being on
    /// the build's critical path with the `Priority=critical` platform property.
    Critical,
    /// Every other action.
    Medium,
}

impl QueuePriority {
    /// The class an action asks for with the `Priority` platform property:
    /// `critical` is [`QueuePriority::Critical`], and no property is `Medium`.
    ///
    /// # Errors
    ///
    /// For any other `Priority` value, so a typo is refused rather than
    /// silently scheduled as an ordinary action.
    pub fn from_platform(properties: &[(String, String)]) -> std::result::Result<Self, String> {
        match properties.iter().find(|(name, _)| name == "Priority") {
            None => Ok(QueuePriority::Medium),
            Some((_, value)) if value == "critical" => Ok(QueuePriority::Critical),
            Some((_, value)) => Err(format!(
                "unsupported Priority {value:?}; supported: critical"
            )),
        }
    }
}

/// Everything a worker needs to run one action.
#[derive(Debug, Clone)]
pub struct ExecutableAction {
    pub operation_id: OperationId,
    pub action_digest: DigestInfo,
    pub command: Vec<String>,
    pub timeout: Duration,
    pub priority: QueuePriority,
    pub output_files: Vec<String>,
    pub output_directories: Vec<String>,
    pub working_directory: Option<String>,
    pub input_root_digest: Option<DigestInfo>,
    /// `Command.environment_variables`, in the order the client sent them.
    pub environment_variables: Vec<(String, String)>,
    /// `Action.do_not_cache`: the result must not be written to the Action Cache.
    pub do_not_cache: bool,
    /// What a worker needs to run the action, from its REAPI platform.
    pub requirements: WorkerRequirements,
    pub network: NetworkPolicy,
    pub limits: ResourceLimits,
    /// Workers lost while running this action; see `ExecutionEngine`.
    pub worker_losses: u32,
    /// `ExecutionPolicy.priority`: lower runs sooner, `0` is the default.
    pub execution_priority: i32,
    /// `RequestMetadata` of the `Execute` call that enqueued the action, which
    /// attributes its metrics and inputs; callers that join it later are not
    /// recorded here.
    pub metadata: Option<RequestMetadata>,
    /// The tenant the action runs for: its operation merges only with that
    /// tenant's, and its result goes to that tenant's Action Cache.
    pub tenant: Tenant,
}

impl ExecutableAction {
    /// The key of the action within its tenant ([`Tenant::scope`]), under
    /// which identical actions merge and its result is cached.
    pub fn key(&self) -> DigestInfo {
        self.tenant.scope(&self.action_digest)
    }
}

struct QueueItem {
    action: ExecutableAction,
    state_machine: Arc<ExecutionStateMachine>,
}

/// Critical and medium queues, critical first, each one a [`FairQueue`]
/// across invocations.
///
/// Identical actions are merged: while a digest is in flight, enqueueing it
/// again returns the operation already running it instead of a new one. The
/// digest stays in flight until [`MultiLevelScheduler::complete_action`] or
/// until [`MultiLevelScheduler::cleanup_stale_actions`] expires it.
pub struct MultiLevelScheduler {
    critical_queue: Mutex<FairQueue>,
    medium_queue: Mutex<FairQueue>,
    in_flight_actions: Arc<DashMap<DigestInfo, InFlightEntry>>,
    /// Actions of each invocation out of the queues: dequeued and neither
    /// put back nor completed.
    running: Mutex<Running>,
    /// The most actions each tenant may run at once.
    caps: TenantCaps,
    stats: Arc<SchedulerStats>,
    /// Signalled on every enqueue, waking one [`MultiLevelScheduler::work_queued`] caller.
    work_notify: Notify,
}

/// Time of the last enqueue and dequeue per queue.
#[derive(Debug, Default)]
struct SchedulerStats {
    critical_enqueued: AtomicInstant,
    critical_dequeued: AtomicInstant,
    medium_enqueued: AtomicInstant,
    medium_dequeued: AtomicInstant,
}

impl MultiLevelScheduler {
    pub fn new() -> Self {
        Self {
            critical_queue: Mutex::new(FairQueue::default()),
            medium_queue: Mutex::new(FairQueue::default()),
            in_flight_actions: Arc::new(DashMap::new()),
            running: Mutex::new(Running::default()),
            caps: TenantCaps::default(),
            stats: Arc::new(SchedulerStats::default()),
            work_notify: Notify::new(),
        }
    }

    /// Caps the actions each tenant runs at once: past its cap, a tenant's
    /// actions stay queued and the others' go first.
    pub fn with_tenant_caps(mut self, caps: TenantCaps) -> Self {
        self.caps = caps;
        self
    }

    fn queue(&self, priority: QueuePriority) -> &Mutex<FairQueue> {
        match priority {
            QueuePriority::Critical => &self.critical_queue,
            QueuePriority::Medium => &self.medium_queue,
        }
    }

    fn enqueued_stat(&self, priority: QueuePriority) -> &AtomicInstant {
        match priority {
            QueuePriority::Critical => &self.stats.critical_enqueued,
            QueuePriority::Medium => &self.stats.medium_enqueued,
        }
    }

    fn dequeued_stat(&self, priority: QueuePriority) -> &AtomicInstant {
        match priority {
            QueuePriority::Critical => &self.stats.critical_dequeued,
            QueuePriority::Medium => &self.stats.medium_dequeued,
        }
    }

    /// Queues `action` at its priority and returns the operation that will
    /// run it: `action.operation_id`, or the id of the operation already
    /// running the same digest.
    pub fn enqueue(
        &self,
        action: ExecutableAction,
        state_machine: Arc<ExecutionStateMachine>,
    ) -> Result<OperationId> {
        let digest = action.key();

        match self.in_flight_actions.entry(digest) {
            Entry::Occupied(existing) => {
                let existing_entry = existing.get();
                warn!(
                    "Action merging: digest {:?} already being processed as {}",
                    digest, existing_entry.operation_id
                );
                return Ok(existing_entry.operation_id);
            }
            Entry::Vacant(slot) => {
                slot.insert(InFlightEntry {
                    operation_id: action.operation_id,
                    inserted_at: Instant::now(),
                    invocation: invocation_of(&action),
                    tenant: action.tenant.clone(),
                    dispatched: false,
                });
            }
        }

        let priority = action.priority;
        let operation_id = action.operation_id;
        self.queue(priority).lock().push(
            QueueItem {
                action,
                state_machine,
            },
            false,
        );
        self.enqueued_stat(priority).refresh();
        debug!("Enqueued to {:?} queue: {}", priority, operation_id);

        self.work_notify.notify_one();
        Ok(operation_id)
    }

    /// Admits an action a worker already runs, reported by the worker after a
    /// leader change, as dispatched. When an operation for the same digest
    /// is queued, because its client resubmitted it first, that operation is
    /// taken out of the queue and returned to be bound to the running
    /// execution instead of `action`'s own.
    pub fn adopt(&self, action: &ExecutableAction) -> Adoption {
        let digest = action.key();
        let dispatched = match self.in_flight_actions.entry(digest) {
            Entry::Vacant(slot) => {
                slot.insert(InFlightEntry {
                    operation_id: action.operation_id,
                    inserted_at: Instant::now(),
                    invocation: invocation_of(action),
                    tenant: action.tenant.clone(),
                    dispatched: false,
                });
                None
            }
            Entry::Occupied(existing) => Some(existing.get().dispatched),
        };
        let adoption = match dispatched {
            None => Adoption::New,
            Some(true) => return Adoption::Running,
            Some(false) => {
                let queued = [QueuePriority::Critical, QueuePriority::Medium]
                    .into_iter()
                    .find_map(|priority| {
                        self.queue(priority)
                            .lock()
                            .drain_where(|item| item.action.key() == digest)
                            .pop()
                    });
                match queued {
                    Some(item) => Adoption::Queued(Box::new(item.action), item.state_machine),
                    None => return Adoption::Running,
                }
            }
        };
        self.mark_dispatched(&digest);
        adoption
    }

    /// Counts `digest`'s action as running for its invocation.
    fn mark_dispatched(&self, digest: &DigestInfo) {
        let Some(mut entry) = self.in_flight_actions.get_mut(digest) else {
            return;
        };
        if !std::mem::replace(&mut entry.dispatched, true) {
            let (tenant, invocation) = (entry.tenant.clone(), entry.invocation.clone());
            drop(entry);
            self.running.lock().add(&tenant, &invocation);
        }
    }

    /// Puts back, at the front of its queue, an action that was dequeued but
    /// never ran (no idle worker matched it, the assignment could not be
    /// delivered, or its worker was lost). Unlike [`enqueue`], it does not
    /// merge with the in-flight entry, which is this same action.
    ///
    /// [`enqueue`]: MultiLevelScheduler::enqueue
    pub fn requeue(&self, action: ExecutableAction, state_machine: Arc<ExecutionStateMachine>) {
        self.put_back(action, state_machine);
        self.work_notify.notify_one();
    }

    /// [`requeue`] without signalling new work: for the dispatcher returning
    /// actions no idle worker matched, which nothing new could run yet.
    ///
    /// [`requeue`]: MultiLevelScheduler::requeue
    pub fn put_back(&self, action: ExecutableAction, state_machine: Arc<ExecutionStateMachine>) {
        self.undispatch(&action.key());
        let priority = action.priority;
        self.queue(priority).lock().push(
            QueueItem {
                action,
                state_machine,
            },
            true,
        );
        self.enqueued_stat(priority).refresh();
    }

    /// Counts `digest`'s action as running for its invocation again no more:
    /// it is back in a queue or finished.
    fn undispatch(&self, digest: &DigestInfo) {
        let Some(mut entry) = self.in_flight_actions.get_mut(digest) else {
            return;
        };
        if std::mem::take(&mut entry.dispatched) {
            let (tenant, invocation) = (entry.tenant.clone(), entry.invocation.clone());
            drop(entry);
            self.running.lock().remove(&tenant, &invocation);
        }
    }

    /// Takes out of the queues every action no client has followed for
    /// longer than `grace`. Their digests stay in flight: the caller
    /// finishes each operation and then completes it.
    pub fn remove_unwatched(
        &self,
        grace: Duration,
    ) -> Vec<(ExecutableAction, Arc<ExecutionStateMachine>)> {
        [QueuePriority::Critical, QueuePriority::Medium]
            .into_iter()
            .flat_map(|priority| {
                self.queue(priority)
                    .lock()
                    .drain_where(|item| item.state_machine.unwatched_for(grace))
            })
            .map(|item| (item.action, item.state_machine))
            .collect()
    }

    /// Takes out of the queues every action queued for longer than `wait`
    /// that `servable` rejects. Their digests stay in flight: the caller
    /// finishes each operation and then completes it.
    pub fn remove_unserved(
        &self,
        wait: Duration,
        servable: impl Fn(&ExecutableAction) -> bool,
    ) -> Vec<(ExecutableAction, Arc<ExecutionStateMachine>)> {
        [QueuePriority::Critical, QueuePriority::Medium]
            .into_iter()
            .flat_map(|priority| {
                self.queue(priority).lock().drain_where(|item| {
                    item.state_machine.in_stage_for() > wait && !servable(&item.action)
                })
            })
            .map(|item| (item.action, item.state_machine))
            .collect()
    }

    /// Returns once an action was enqueued or requeued since the last call;
    /// one signalled while nobody waits is kept for the next call.
    pub async fn work_queued(&self) {
        self.work_notify.notified().await;
    }

    /// Takes the next action, if any: the critical queue always goes first.
    /// Actions of a tenant at its cap are not taken until one of its running
    /// ones finishes.
    pub fn dequeue(&self) -> Option<(ExecutableAction, Arc<ExecutionStateMachine>)> {
        self.try_dequeue(QueuePriority::Critical)
            .or_else(|| self.try_dequeue(QueuePriority::Medium))
            .map(|item| (item.action, item.state_machine))
    }

    fn try_dequeue(&self, priority: QueuePriority) -> Option<QueueItem> {
        let mut queue = self.queue(priority).lock();
        let mut running = self.running.lock();
        let item = queue.pop(&running, &self.caps)?;
        if let Some(mut entry) = self.in_flight_actions.get_mut(&item.action.key()) {
            if !entry.dispatched {
                entry.dispatched = true;
                running.add(&entry.tenant, &entry.invocation);
            }
        }
        drop(running);
        drop(queue);
        self.dequeued_stat(priority).refresh();
        Some(item)
    }

    /// Releases `digest`, so the next identical action is scheduled anew.
    pub fn complete_action(&self, digest: &DigestInfo) {
        self.undispatch(digest);
        self.in_flight_actions.remove(digest);
        debug!("Action completed and removed from in_flight: {:?}", digest);
    }

    /// Each tenant with actions queued or running: `(tenant, queued, running)`.
    pub fn tenant_load(&self) -> Vec<(Tenant, usize, usize)> {
        let mut load: HashMap<Tenant, (usize, usize)> = HashMap::new();
        for priority in [QueuePriority::Critical, QueuePriority::Medium] {
            for (tenant, queue) in &self.queue(priority).lock().tenants {
                load.entry(tenant.clone()).or_default().0 += queue.queues.len();
            }
        }
        for (tenant, running) in &self.running.lock().by_tenant {
            load.entry(tenant.clone()).or_default().1 += running;
        }
        let mut load: Vec<_> = load
            .into_iter()
            .map(|(tenant, (queued, running))| (tenant, queued, running))
            .collect();
        load.sort_by(|a, b| a.0.cmp(&b.0));
        load
    }

    /// Actions waiting in every queue.
    pub fn queued_len(&self) -> usize {
        [QueuePriority::Critical, QueuePriority::Medium]
            .into_iter()
            .map(|priority| self.queue(priority).lock().len())
            .sum()
    }

    pub fn stats(&self) -> SchedulerQueueStats {
        SchedulerQueueStats {
            critical_queued: self.critical_queue.lock().len(),
            medium_queued: self.medium_queue.lock().len(),
            in_flight: self.in_flight_actions.len(),
        }
    }

    /// Releases every in-flight digest admitted more than `max_age` ago and
    /// returns how many were released. Bounds the in-flight map when an
    /// operation never reports completion.
    pub fn cleanup_stale_actions(&self, max_age: Duration) -> usize {
        let now = Instant::now();
        let stale_keys: Vec<DigestInfo> = self
            .in_flight_actions
            .iter()
            .filter(|entry| now.duration_since(entry.value().inserted_at) > max_age)
            .map(|entry| *entry.key())
            .collect();

        let mut removed = 0;
        for key in stale_keys {
            self.undispatch(&key);
            if self.in_flight_actions.remove(&key).is_some() {
                removed += 1;
                warn!("Removed stale in-flight action: {:?}", key);
            }
        }
        removed
    }
}

impl Default for MultiLevelScheduler {
    fn default() -> Self {
        Self::new()
    }
}

/// Queue depths and in-flight count at one instant.
#[derive(Debug, Clone)]
pub struct SchedulerQueueStats {
    pub critical_queued: usize,
    pub medium_queued: usize,
    pub in_flight: usize,
}

impl fmt::Display for SchedulerQueueStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Scheduler[critical={}, medium={}, in_flight={}]",
            self.critical_queued, self.medium_queued, self.in_flight
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(digest: DigestInfo, command: &str) -> ExecutableAction {
        ExecutableAction {
            operation_id: OperationId::generate(),
            action_digest: digest,
            command: vec![command.to_string()],
            timeout: Duration::from_secs(60),
            priority: QueuePriority::Medium,
            output_files: vec![],
            output_directories: vec![],
            working_directory: None,
            input_root_digest: None,
            environment_variables: vec![],
            do_not_cache: false,
            requirements: WorkerRequirements::default(),
            network: NetworkPolicy::default(),
            limits: ResourceLimits::default(),
            worker_losses: 0,
            metadata: None,
            execution_priority: 0,
            tenant: Tenant::shared(),
        }
    }

    fn digest(hash: &str, size: i64) -> DigestInfo {
        DigestInfo::new(hash, size).unwrap()
    }

    /// Enqueues `count` distinct actions of `invocation` at `priority`.
    fn enqueue_many(
        scheduler: &MultiLevelScheduler,
        invocation: &str,
        priority: i32,
        count: usize,
    ) {
        enqueue_many_for(scheduler, "", invocation, priority, count);
    }

    /// [`enqueue_many`] for `tenant` (empty for the shared one).
    fn enqueue_many_for(
        scheduler: &MultiLevelScheduler,
        tenant: &str,
        invocation: &str,
        priority: i32,
        count: usize,
    ) {
        for n in 0..count {
            let hash = format!("{:064x}", fastrand::u64(..) as u128 * 1_000 + n as u128);
            let mut action = action(digest(&hash, 1), invocation);
            action.priority = QueuePriority::Medium;
            action.execution_priority = priority;
            action.metadata = Some(RequestMetadata {
                tool_invocation_id: invocation.to_string(),
                ..Default::default()
            });
            action.tenant = Tenant::parse(tenant).unwrap_or_default();
            let sm = Arc::new(ExecutionStateMachine::new(
                action.operation_id,
                action.key(),
            ));
            scheduler.enqueue(action, sm).unwrap();
        }
    }

    /// The invocations of the next `count` dequeued actions, which stay
    /// dispatched.
    fn dequeue_invocations(scheduler: &MultiLevelScheduler, count: usize) -> Vec<String> {
        (0..count)
            .map(|_| scheduler.dequeue().unwrap().0.command[0].clone())
            .collect()
    }

    #[test]
    fn a_small_build_queued_behind_a_large_one_is_served_alongside_it() {
        let scheduler = MultiLevelScheduler::new();
        enqueue_many(&scheduler, "large", 0, 200);
        enqueue_many(&scheduler, "small", 0, 2);

        assert_eq!(
            dequeue_invocations(&scheduler, 4),
            ["large", "small", "large", "small"],
            "first in, first out would serve the 200 large actions first"
        );
    }

    #[test]
    fn a_tenant_with_many_builds_gets_one_share_not_one_per_build() {
        let scheduler = MultiLevelScheduler::new();
        for build in ["acme-1", "acme-2", "acme-3"] {
            enqueue_many_for(&scheduler, "acme", build, 0, 20);
        }
        enqueue_many_for(&scheduler, "globex", "globex-1", 0, 20);

        let served = dequeue_invocations(&scheduler, 12);
        let globex = served.iter().filter(|i| *i == "globex-1").count();
        assert_eq!(globex, 6, "half the workers, not a quarter: {served:?}");
        let acme: Vec<_> = served.iter().filter(|i| i.starts_with("acme")).collect();
        for build in ["acme-1", "acme-2", "acme-3"] {
            assert_eq!(
                acme.iter().filter(|i| **i == build).count(),
                2,
                "acme's share is split across its builds: {served:?}"
            );
        }
    }

    #[test]
    fn the_load_of_each_tenant_counts_its_queued_and_running_actions() {
        let scheduler = MultiLevelScheduler::new();
        enqueue_many_for(&scheduler, "acme", "acme-1", 0, 3);
        enqueue_many_for(&scheduler, "globex", "globex-1", 0, 1);
        scheduler.dequeue().unwrap();
        scheduler.dequeue().unwrap();

        let load: Vec<_> = scheduler
            .tenant_load()
            .into_iter()
            .map(|(tenant, queued, running)| (tenant.as_str().to_string(), queued, running))
            .collect();
        assert_eq!(
            load,
            vec![("acme".to_string(), 2, 1), ("globex".to_string(), 0, 1)]
        );
    }

    #[test]
    fn a_tenant_at_its_cap_waits_and_the_others_go_first() {
        let scheduler = MultiLevelScheduler::new().with_tenant_caps(TenantCaps::parse("acme=1").0);
        enqueue_many_for(&scheduler, "acme", "acme-1", 0, 3);
        enqueue_many_for(&scheduler, "globex", "globex-1", 0, 2);

        let (acme, _) = scheduler.dequeue().unwrap();
        assert_eq!(acme.command[0], "acme-1");
        assert_eq!(
            dequeue_invocations(&scheduler, 2),
            ["globex-1", "globex-1"],
            "acme ran first, then waits at its cap"
        );
        assert!(scheduler.dequeue().is_none(), "only acme's are left");
        assert_eq!(scheduler.queued_len(), 2);

        scheduler.complete_action(&acme.key());
        assert_eq!(scheduler.dequeue().unwrap().0.command[0], "acme-1");
    }

    #[test]
    fn a_hundred_more_priority_points_halve_an_invocations_share() {
        let scheduler = MultiLevelScheduler::new();
        enqueue_many(&scheduler, "urgent", 0, 50);
        enqueue_many(&scheduler, "batch", 100, 50);

        let served = dequeue_invocations(&scheduler, 30);
        let urgent = served.iter().filter(|i| *i == "urgent").count();
        assert_eq!((urgent, 30 - urgent), (20, 10), "{served:?}");
    }

    #[test]
    fn put_back_and_completion_stop_counting_an_action_as_running() {
        let scheduler = MultiLevelScheduler::new();
        enqueue_many(&scheduler, "a", 0, 2);
        enqueue_many(&scheduler, "b", 0, 2);

        let (first, sm) = scheduler.dequeue().unwrap();
        assert_eq!(scheduler.running.lock().invocation("a"), 1);
        scheduler.put_back(first, sm);
        assert!(scheduler.running.lock().is_empty());

        let (next, _) = scheduler.dequeue().unwrap();
        assert_eq!(next.command[0], "a", "put back, it keeps its turn");
        scheduler.complete_action(&next.action_digest);
        assert!(scheduler.running.lock().is_empty());
        scheduler.complete_action(&next.action_digest);
        assert!(
            scheduler.running.lock().is_empty(),
            "completing twice counts once"
        );
    }

    #[test]
    fn a_critical_action_is_dequeued_before_everything_queued_earlier() {
        let scheduler = MultiLevelScheduler::new();
        for i in 1..=20u32 {
            let d = digest(&format!("{i:064x}"), 1);
            let a = action(d, "echo");
            let sm = Arc::new(ExecutionStateMachine::new(a.operation_id, d));
            scheduler.enqueue(a, sm).unwrap();
        }
        let critical_digest = digest(&format!("{:064x}", 999u32), 1);
        let mut critical = action(critical_digest, "webpack");
        critical.priority = QueuePriority::Critical;
        let sm = Arc::new(ExecutionStateMachine::new(
            critical.operation_id,
            critical_digest,
        ));
        let critical_id = scheduler.enqueue(critical, sm).unwrap();

        let (first, _) = scheduler.dequeue().unwrap();
        assert_eq!(first.operation_id, critical_id);
        assert_eq!(scheduler.queued_len(), 20);
    }

    #[test]
    fn the_priority_property_picks_the_critical_queue_and_rejects_typos() {
        let props = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(n, v)| (n.to_string(), v.to_string()))
                .collect()
        };
        assert_eq!(
            QueuePriority::from_platform(&props(&[("Priority", "critical")])),
            Ok(QueuePriority::Critical)
        );
        assert_eq!(
            QueuePriority::from_platform(&props(&[("OSFamily", "linux")])),
            Ok(QueuePriority::Medium)
        );
        assert!(QueuePriority::from_platform(&props(&[("Priority", "urgent")])).is_err());
    }

    #[test]
    fn enqueued_action_is_dequeued() {
        let scheduler = MultiLevelScheduler::new();
        let digest = digest(
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
            1024,
        );
        let action = action(digest, "echo");
        let sm = Arc::new(ExecutionStateMachine::new(action.operation_id, digest));

        let op_id = scheduler.enqueue(action, sm).unwrap();
        assert_eq!(scheduler.stats().medium_queued, 1);

        let (dequeued, _) = scheduler.dequeue().unwrap();
        assert_eq!(dequeued.operation_id, op_id);
    }

    #[test]
    fn identical_in_flight_actions_are_merged() {
        let scheduler = MultiLevelScheduler::new();
        let digest = digest(
            "54093d159648c4e0858b989afc5a8333aedf8e96e9c58d1f7b1d0f0b6147f4c1",
            2048,
        );
        let action1 = action(digest, "cmd1");
        let action2 = action(digest, "cmd2");
        let sm1 = Arc::new(ExecutionStateMachine::new(action1.operation_id, digest));
        let sm2 = Arc::new(ExecutionStateMachine::new(action2.operation_id, digest));

        let op_id1 = scheduler.enqueue(action1, sm1).unwrap();
        let op_id2 = scheduler.enqueue(action2, sm2).unwrap();

        assert_eq!(op_id1, op_id2);
        assert_eq!(scheduler.stats().medium_queued, 1);
    }

    #[test]
    fn identical_actions_of_different_tenants_are_not_merged() {
        let scheduler = MultiLevelScheduler::new();
        let digest = digest(
            "54093d159648c4e0858b989afc5a8333aedf8e96e9c58d1f7b1d0f0b6147f4c1",
            2048,
        );
        let submit = |tenant: &str| {
            let mut action = action(digest, "cmd");
            action.tenant = Tenant::parse(tenant).unwrap();
            let sm = Arc::new(ExecutionStateMachine::new(
                action.operation_id,
                action.key(),
            ));
            (action.operation_id, scheduler.enqueue(action, sm).unwrap())
        };

        let (acme, acme_owner) = submit("acme");
        let (globex, globex_owner) = submit("globex");
        let (_, acme_again) = submit("acme");

        assert_eq!(acme_owner, acme);
        assert_eq!(
            globex_owner, globex,
            "another tenant gets its own operation"
        );
        assert_eq!(acme_again, acme, "the same tenant joins its operation");
        assert_eq!(scheduler.stats().medium_queued, 2);
    }

    #[test]
    fn concurrent_identical_actions_are_queued_once() {
        const CALLERS: usize = 16;
        let digest = digest(
            "54093d159648c4e0858b989afc5a8333aedf8e96e9c58d1f7b1d0f0b6147f4c1",
            2048,
        );
        for _ in 0..200 {
            let scheduler = Arc::new(MultiLevelScheduler::new());
            let barrier = Arc::new(std::sync::Barrier::new(CALLERS));
            let owners: Vec<OperationId> = (0..CALLERS)
                .map(|_| {
                    let (scheduler, barrier) = (scheduler.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        let action = action(digest, "cmd");
                        let sm = Arc::new(ExecutionStateMachine::new(action.operation_id, digest));
                        barrier.wait();
                        scheduler.enqueue(action, sm).unwrap()
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|caller| caller.join().unwrap())
                .collect();

            assert!(owners.iter().all(|owner| *owner == owners[0]), "{owners:?}");
            assert_eq!(scheduler.queued_len(), 1);
        }
    }
}
