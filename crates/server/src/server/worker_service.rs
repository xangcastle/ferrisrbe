//! Worker control plane: the bidirectional `StreamWork` RPC that remote
//! workers hold open to receive assignments and report back.
//!
//! A worker registers first; from then on the server pushes work assignments
//! down the stream while the worker sends heartbeats, progress and results
//! up it. When the stream ends the worker is unregistered and the actions it
//! was running go back to the queue. A registration may list what the worker
//! still runs from a previous leader, which this one adopts.

use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
use tracing::{debug, error, info, warn};

use rbe_proto::ferris::rbe::worker::worker_service_server::{WorkerService, WorkerServiceServer};
use rbe_proto::ferris::rbe::worker::{
    server_message, worker_heartbeat, worker_message, Digest, EnvironmentVariable,
    ExecutionResult as ProtoExecutionResult, NetworkAccess, RegistrationAck, ServerConfig,
    ServerMessage, WorkAssignment as ProtoWorkAssignment, WorkerHeartbeat, WorkerMessage,
    WorkerRegistration,
};

use crate::server::audit;
use rbe_core::role::Role;
use rbe_core::tenant::{request_membership, Membership, Tenant};
use rbe_core::types::DigestInfo;
use rbe_core::worker_report::InputGroup;
use rbe_execution::engine::{ExecutionEngine, WorkerReport};
use rbe_execution::scheduler::{ExecutableAction, QueuePriority};
use rbe_fleet::{
    ExecutionResult, InputStats, NetworkPolicy, OutputDirectory, OutputFile, OutputSymlink,
    PhaseTimestamps, Registration, ResourceLimits, WorkAssignment, WorkerInfo, WorkerRegistry,
    WorkerRequirements, WorkerState,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Server messages buffered per worker stream.
const OUTBOUND_CHANNEL_DEPTH: usize = 1024;

/// Assignments buffered per worker before the scheduler blocks on it.
const ASSIGNMENT_CHANNEL_DEPTH: usize = 100;

/// Heartbeat interval requested from workers at registration.
const HEARTBEAT_INTERVAL_SECS: i32 = 30;

/// CAS address handed to workers when `CAS_ENDPOINT` is unset.
const DEFAULT_CAS_ENDPOINT: &str = "rbe-cache:9094";

/// Default gRPC message limit in both directions, overridable with
/// `FERRIS_MAX_GRPC_MSG_SIZE` (bytes).
const DEFAULT_MAX_GRPC_MSG_SIZE: usize = 100 * 1024 * 1024;

type Outbound = mpsc::Sender<Result<ServerMessage, Status>>;

/// `WorkerService` feeding the [`WorkerRegistry`] and the [`ExecutionEngine`].
pub struct WorkerServiceImpl {
    worker_registry: Arc<WorkerRegistry>,
    execution_engine: Arc<ExecutionEngine>,
    role: Role,
}

impl WorkerServiceImpl {
    pub fn new(
        worker_registry: Arc<WorkerRegistry>,
        execution_engine: Arc<ExecutionEngine>,
    ) -> Self {
        Self {
            worker_registry,
            execution_engine,
            role: Role::standalone(),
        }
    }

    /// Takes workers only while `role` leads, and closes their streams when
    /// it closes, so they reconnect to the next leader.
    pub fn with_role(mut self, role: Role) -> Self {
        self.role = role;
        self
    }

    /// The tonic server for this service, with message limits of
    /// [`DEFAULT_MAX_GRPC_MSG_SIZE`] unless `FERRIS_MAX_GRPC_MSG_SIZE` is set.
    pub fn into_service(self) -> WorkerServiceServer<Self> {
        let max_msg_size =
            rbe_core::env::parsed_or("FERRIS_MAX_GRPC_MSG_SIZE", DEFAULT_MAX_GRPC_MSG_SIZE);
        WorkerServiceServer::new(self)
            .max_decoding_message_size(max_msg_size)
            .max_encoding_message_size(max_msg_size)
    }
}

/// Who opened a worker stream, for the audit trail.
struct Caller {
    principal: String,
    peer: String,
    /// The tenant the worker's credential binds it to.
    tenant: Option<Tenant>,
}

/// The worker a stream registered: every heartbeat and result the stream
/// carries is its own, whatever worker id the message names.
struct StreamWorker {
    id: String,
    /// The assignment channel of this stream's registration; a later
    /// registration of the same id has another.
    assignments: mpsc::WeakSender<WorkAssignment>,
}

impl StreamWorker {
    /// Whether this stream still holds the worker's registration.
    fn registered(&self, registry: &WorkerRegistry) -> bool {
        self.assignments
            .upgrade()
            .is_some_and(|tx| registry.holds(&self.id, &tx))
    }
}

/// Registers the worker, starts forwarding its assignments down `outbound`
/// and acknowledges the registration. `running` are the execution ids it
/// still runs: their slots are taken from the start, so nothing is
/// dispatched into them before they are adopted. Returns the registered
/// worker and whether it replaced an earlier stream's registration, or
/// `None` when the registration is rejected or the stream is already closed.
async fn register(
    registration: WorkerRegistration,
    running: Vec<String>,
    registry: &WorkerRegistry,
    outbound: &Outbound,
    caller: &Caller,
) -> Option<(StreamWorker, Registration)> {
    info!(
        "Worker registration: {} (type: {:?})",
        registration.worker_id, registration.worker_type
    );
    let worker_id = registration.worker_id.clone();
    let (assignment_tx, mut assignment_rx) =
        mpsc::channel::<WorkAssignment>(ASSIGNMENT_CHANNEL_DEPTH);
    let assignments = assignment_tx.downgrade();
    let outcome = if worker_id.is_empty() {
        error!("Rejecting registration: empty worker_id");
        Registration::Refused
    } else {
        registry.register(WorkerInfo {
            worker_id: worker_id.clone(),
            worker_type: registration.worker_type.clone(),
            labels: registration.labels.clone(),
            state: WorkerState::Idle,
            capacity: registration
                .capabilities
                .as_ref()
                .and_then(|c| usize::try_from(c.max_concurrent).ok())
                .filter(|&n| n > 0)
                .unwrap_or(1),
            running,
            last_heartbeat: Instant::now(),
            assignment_tx,
            tenant: caller.tenant.clone(),
        })
    };
    info!(
        target: audit::TARGET,
        event = "worker_registration",
        principal = caller.principal,
        peer = caller.peer,
        worker_id,
        labels = ?registration.labels,
        tenant = caller.tenant.as_ref().map_or("", |t| t.as_str()),
        accepted = outcome != Registration::Refused,
    );
    if outcome == Registration::Refused {
        return None;
    }

    let forward = outbound.clone();
    tokio::spawn(async move {
        while let Some(assignment) = assignment_rx.recv().await {
            let msg = ServerMessage {
                payload: Some(server_message::Payload::Assignment(convert_assignment(
                    assignment,
                ))),
            };
            if forward.send(Ok(msg)).await.is_err() {
                break;
            }
        }
    });

    let ack = ServerMessage {
        payload: Some(server_message::Payload::Ack(RegistrationAck {
            accepted: true,
            message: "Worker registered successfully".to_string(),
            config: Some(ServerConfig {
                cas_endpoint: rbe_core::env::var("FERRIS_CAS_ENDPOINT")
                    .unwrap_or_else(|_| DEFAULT_CAS_ENDPOINT.to_string()),
                heartbeat_interval_sec: HEARTBEAT_INTERVAL_SECS,
            }),
        })),
    };
    let worker = StreamWorker {
        id: worker_id,
        assignments,
    };
    if outbound.send(Ok(ack)).await.is_err() {
        error!("Failed to send ACK to worker {}", worker.id);
        if let Some(tx) = worker.assignments.upgrade() {
            registry.unregister_stream(&worker.id, &tx);
        }
        return None;
    }
    Some((worker, outcome))
}

/// Records a heartbeat of the stream's `worker` and returns whether this
/// stream still holds its registration.
fn record_heartbeat(
    heartbeat: WorkerHeartbeat,
    worker: &StreamWorker,
    registry: &WorkerRegistry,
) -> bool {
    debug!(
        "Heartbeat from worker {}: state={:?}",
        worker.id, heartbeat.state
    );
    if heartbeat.worker_id != worker.id {
        warn!(
            "Worker {} sent a heartbeat naming {}; it counts as its own",
            worker.id, heartbeat.worker_id
        );
    }
    if !worker.registered(registry) {
        return false;
    }
    if heartbeat.state == worker_heartbeat::State::Draining as i32 {
        info!("Worker {} is draining", worker.id);
        registry.mark_draining(&worker.id);
        return true;
    }
    let healthy = heartbeat.state != worker_heartbeat::State::Unhealthy as i32;
    registry.heartbeat(&worker.id, healthy)
}

/// The engine's form of a worker-reported result; stdout and stderr arrive
/// inline or, when large, as the digest the worker stored them under. A
/// non-empty `error` marks an action that could not run.
fn internal_result(result: ProtoExecutionResult) -> ExecutionResult {
    let stored = |digest: &Option<Digest>| {
        digest
            .as_ref()
            .and_then(|d| DigestInfo::new(&d.hash, d.size_bytes).ok())
    };
    let stdout_digest = stored(&result.stdout_digest);
    let stderr_digest = stored(&result.stderr_digest);
    let output_files = result
        .output_files
        .iter()
        .map(|f| OutputFile {
            path: f.path.clone(),
            digest: f
                .digest
                .as_ref()
                .map(|d| d.hash.clone())
                .unwrap_or_default(),
            size_bytes: f.digest.as_ref().map(|d| d.size_bytes).unwrap_or(0),
            is_executable: f.is_executable,
        })
        .collect();
    let output_directories = result
        .output_directories
        .iter()
        .map(|d| OutputDirectory {
            path: d.path.clone(),
            digest: d
                .tree_digest
                .as_ref()
                .map(|t| t.hash.clone())
                .unwrap_or_default(),
            size_bytes: d.tree_digest.as_ref().map(|t| t.size_bytes).unwrap_or(0),
        })
        .collect();
    let output_symlinks = result
        .output_symlinks
        .iter()
        .map(|s| OutputSymlink {
            path: s.path.clone(),
            target: s.target.clone(),
        })
        .collect();

    ExecutionResult {
        execution_id: result.execution_id,
        exit_code: result.exit_code,
        stdout: result.stdout,
        stderr: result.stderr,
        stdout_digest,
        stderr_digest,
        output_files,
        output_directories,
        output_symlinks,
        execution_duration: Duration::from_millis(result.execution_duration_ms as u64),
        error: Some(result.error).filter(|e| !e.is_empty()),
        missing_blobs: result
            .missing_blobs
            .iter()
            .filter_map(|d| DigestInfo::new(&d.hash, d.size_bytes).ok())
            .collect(),
        timed_out: result.timed_out,
        worker_id: result.worker_id,
        timestamps: result
            .timestamps
            .map(|t| PhaseTimestamps {
                worker_start_ms: t.worker_start_ms,
                input_fetch_start_ms: t.input_fetch_start_ms,
                input_fetch_completed_ms: t.input_fetch_completed_ms,
                execution_start_ms: t.execution_start_ms,
                execution_completed_ms: t.execution_completed_ms,
                output_upload_start_ms: t.output_upload_start_ms,
                output_upload_completed_ms: t.output_upload_completed_ms,
                worker_completed_ms: t.worker_completed_ms,
            })
            .unwrap_or_default(),
        input_stats: result.input_stats.map(|s| InputStats {
            files: s.files,
            bytes: s.bytes,
            cached_files: s.cached_files,
            downloaded_bytes: s.downloaded_bytes,
            cache_age_secs: s.cache_age_secs,
            groups: s
                .groups
                .into_iter()
                .map(|g| InputGroup {
                    name: g.name,
                    files: g.files,
                    bytes: g.bytes,
                })
                .collect(),
        }),
    }
}

#[tonic::async_trait]
impl WorkerService for WorkerServiceImpl {
    type StreamWorkStream = ReceiverStream<Result<ServerMessage, Status>>;

    /// Serves one worker for the lifetime of its stream. Messages before
    /// registration are ignored, a second registration closes the stream,
    /// and heartbeats and results count for the worker the stream
    /// registered, whatever worker id they name: a credential acts only for
    /// the worker it registered.
    ///
    /// A worker that registers again on a new stream while the old one
    /// still holds it keeps the executions it lists as running; the old
    /// stream's end then leaves the new registration alone.
    ///
    /// A registered worker the server dropped meanwhile (the heartbeat
    /// reaper does, after a silence) is told `UNAVAILABLE` on its next
    /// heartbeat and its stream ends, so it reconnects and registers again
    /// instead of staying connected without ever getting work.
    async fn stream_work(
        &self,
        request: Request<Streaming<WorkerMessage>>,
    ) -> Result<Response<Self::StreamWorkStream>, Status> {
        self.role.require_leader()?;
        let caller = Caller {
            principal: audit::principal_of(&request),
            peer: request
                .remote_addr()
                .map_or_else(|| "unknown".to_string(), |addr| addr.to_string()),
            tenant: match request_membership(&request) {
                Membership::Of(tenants) => tenants.into_iter().next(),
                Membership::Unscoped | Membership::Operator => None,
            },
        };
        let mut inbound = request.into_inner();
        let (outbound, rx) = mpsc::channel::<Result<ServerMessage, Status>>(OUTBOUND_CHANNEL_DEPTH);

        let registry = self.worker_registry.clone();
        let engine = self.execution_engine.clone();
        let result_tx = engine.result_sender();
        let role = self.role.clone();

        tokio::spawn(async move {
            let mut worker: Option<StreamWorker> = None;
            info!("Starting worker message loop for new connection");

            loop {
                let msg = tokio::select! {
                    () = role.closed() => {
                        let _ = outbound.send(Err(Role::closed_status())).await;
                        break;
                    }
                    msg = inbound.message() => match msg {
                        Ok(Some(msg)) => msg,
                        _ => break,
                    },
                };
                let registered = match (&msg.payload, &worker) {
                    (Some(worker_message::Payload::Registration(_)), Some(worker)) => {
                        warn!(
                            "Worker {} registered twice on one stream; closing it",
                            worker.id
                        );
                        let _ = outbound
                            .send(Err(Status::failed_precondition(
                                "this stream already registered a worker",
                            )))
                            .await;
                        break;
                    }
                    (Some(worker_message::Payload::Registration(_)) | None, _) => None,
                    (Some(_), None) => {
                        warn!("Ignoring a worker message sent before its registration");
                        continue;
                    }
                    (Some(_), Some(worker)) => Some(worker),
                };
                match msg.payload {
                    Some(worker_message::Payload::Registration(mut registration)) => {
                        let running = std::mem::take(&mut registration.running);
                        let running_ids: Vec<String> =
                            running.iter().map(|a| a.execution_id.clone()).collect();
                        match register(
                            registration,
                            running_ids.clone(),
                            &registry,
                            &outbound,
                            &caller,
                        )
                        .await
                        {
                            Some((registered, outcome)) => {
                                let id = registered.id.clone();
                                if outcome == Registration::Replaced {
                                    engine.worker_lost_except(&id, &running_ids).await;
                                }
                                if !running.is_empty() {
                                    let adopted = engine
                                        .adopt(
                                            &id,
                                            running
                                                .into_iter()
                                                .filter_map(|assignment| {
                                                    adopted_action(
                                                        assignment,
                                                        caller.tenant.as_ref(),
                                                    )
                                                })
                                                .collect(),
                                        )
                                        .await;
                                    info!(
                                        "Worker {} registered with {} running executions adopted",
                                        id, adopted
                                    );
                                }
                                worker = Some(registered);
                            }
                            None => break,
                        }
                    }
                    Some(worker_message::Payload::Heartbeat(heartbeat)) => {
                        let Some(registered) = registered else {
                            continue;
                        };
                        if !record_heartbeat(heartbeat, registered, &registry) {
                            warn!(
                                "Worker {} was dropped by the server or registered on another stream; closing this one so it registers again",
                                registered.id
                            );
                            worker = None;
                            let _ = outbound
                                .send(Err(Status::unavailable(
                                    "the server no longer holds this worker on this stream; register again",
                                )))
                                .await;
                            break;
                        }
                    }
                    Some(worker_message::Payload::ExecutionUpdate(update)) => {
                        debug!(
                            "Execution update from worker {}: exec={} state={:?} progress={}%",
                            registered.map_or("", |w| w.id.as_str()),
                            update.execution_id,
                            update.state(),
                            update.progress_percent
                        );
                    }
                    Some(worker_message::Payload::Result(mut result)) => {
                        let Some(registered) = registered else {
                            continue;
                        };
                        if result.worker_id != registered.id {
                            warn!(
                                "Worker {} sent a result naming {}; it counts as its own",
                                registered.id, result.worker_id
                            );
                            result.worker_id.clone_from(&registered.id);
                        }
                        info!(
                            "Execution result from worker {}: exec={} exit_code={} output_files={} output_dirs={}",
                            result.worker_id, result.execution_id, result.exit_code,
                            result.output_files.len(), result.output_directories.len()
                        );
                        let report = WorkerReport::Result(
                            registered.id.clone(),
                            Box::new(internal_result(result)),
                        );
                        if let Err(e) = result_tx.send(report).await {
                            error!("Failed to send result to engine: {}", e);
                        }
                    }
                    None => warn!("Received WorkerMessage with no payload"),
                }
            }

            if let Some(worker) = worker {
                let held = worker
                    .assignments
                    .upgrade()
                    .is_some_and(|tx| registry.unregister_stream(&worker.id, &tx));
                if !held {
                    info!(
                        "Worker {} disconnected from a stream it no longer held",
                        worker.id
                    );
                } else {
                    if result_tx
                        .send(WorkerReport::Lost(worker.id.clone()))
                        .await
                        .is_err()
                    {
                        engine.worker_lost(&worker.id).await;
                    }
                    info!("Worker {} disconnected and unregistered", worker.id);
                }
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

/// The execution id and action of an assignment a worker reports running
/// at registration; `None` when its digests do not parse. The action digest
/// travels as `<hash>-<size>` in `hash` (see [`convert_assignment`]).
///
/// The tenant comes from the worker, so a worker whose credential binds it
/// to a tenant (`bound`) adopts only that tenant's actions, the same rule
/// that dispatches work to it: otherwise it could take over another
/// tenant's operation and record its result in that tenant's Action Cache.
fn adopted_action(
    assignment: ProtoWorkAssignment,
    bound: Option<&Tenant>,
) -> Option<(String, ExecutableAction)> {
    let digest = |d: &Digest| {
        let (hash, size) = match d.hash.rsplit_once('-') {
            Some((hash, size)) if d.size_bytes == 0 => (hash, size.parse().ok()?),
            _ => (d.hash.as_str(), d.size_bytes),
        };
        DigestInfo::new(hash, size).ok()
    };
    let action_digest = digest(assignment.action_digest.as_ref()?)?;
    let input_root_digest = match &assignment.input_root_digest {
        Some(d) => Some(digest(d)?),
        None => None,
    };
    let tenant = if assignment.tenant.is_empty() {
        Tenant::shared()
    } else {
        Tenant::parse(&assignment.tenant)?
    };
    if let Some(bound) = bound.filter(|bound| **bound != tenant) {
        warn!(
            "Not adopting execution {} of tenant {}: the worker serves {}",
            assignment.execution_id,
            tenant.as_str(),
            bound.as_str()
        );
        return None;
    }
    let network = match assignment.network() {
        NetworkAccess::NetworkWorkerDefault => NetworkPolicy::WorkerDefault,
        NetworkAccess::NetworkOff => NetworkPolicy::Off,
        NetworkAccess::NetworkOn => NetworkPolicy::On,
    };
    let action = ExecutableAction {
        operation_id: rbe_execution::state_machine::OperationId(0),
        action_digest,
        command: assignment.command,
        timeout: Duration::from_secs(assignment.timeout_sec.max(0) as u64),
        priority: QueuePriority::Medium,
        output_files: assignment.output_files,
        output_directories: assignment.output_directories,
        working_directory: Some(assignment.working_directory).filter(|dir| !dir.is_empty()),
        input_root_digest,
        environment_variables: assignment
            .environment_variables
            .into_iter()
            .map(|var| (var.name, var.value))
            .collect(),
        do_not_cache: assignment.do_not_cache,
        requirements: WorkerRequirements {
            tenant: tenant.clone(),
            ..Default::default()
        },
        network,
        limits: ResourceLimits {
            cpu_millicores: assignment.cpu_millicores,
            memory_bytes: assignment.memory_bytes,
        },
        worker_losses: 0,
        execution_priority: 0,
        metadata: None,
        tenant,
    };
    Some((assignment.execution_id, action))
}

/// The wire form of an assignment. The input root travels internally as
/// `<hash>-<size>`; a value without a parsable size is sent with size `0`,
/// as is the action digest, whose size is not tracked.
fn convert_assignment(internal: WorkAssignment) -> ProtoWorkAssignment {
    let input_root_digest = internal.input_root_digest.map(|s| {
        let parsed = s
            .rsplit_once('-')
            .and_then(|(hash, size)| Some((hash.to_string(), size.parse::<i64>().ok()?)));
        let (hash, size_bytes) = parsed.unwrap_or((s, 0));
        Digest { hash, size_bytes }
    });

    ProtoWorkAssignment {
        execution_id: internal.execution_id,
        action_digest: internal.action_digest.map(|h| Digest {
            hash: h,
            size_bytes: 0,
        }),
        input_root_digest,
        timeout_sec: internal.timeout.as_secs() as i32,
        command: internal.command,
        environment_variables: internal
            .environment_variables
            .into_iter()
            .map(|(name, value)| EnvironmentVariable { name, value })
            .collect(),
        output_files: internal.output_files,
        output_directories: internal.output_directories,
        working_directory: internal.working_directory.unwrap_or_default(),
        network: match internal.network {
            NetworkPolicy::WorkerDefault => NetworkAccess::NetworkWorkerDefault,
            NetworkPolicy::Off => NetworkAccess::NetworkOff,
            NetworkPolicy::On => NetworkAccess::NetworkOn,
        } as i32,
        do_not_cache: internal.do_not_cache,
        tenant: internal.tenant.as_str().to_string(),
        cpu_millicores: internal.limits.cpu_millicores,
        memory_bytes: internal.limits.memory_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_assignment_reported_back_rebuilds_the_action_it_came_from() {
        let action_digest = DigestInfo::new(&"a".repeat(64), 142).unwrap();
        let input_root = DigestInfo::new(&"b".repeat(64), 77).unwrap();
        let wire = convert_assignment(WorkAssignment {
            execution_id: "exec-42".to_string(),
            action_digest: Some(action_digest.to_string()),
            input_root_digest: Some(input_root.to_string()),
            command: vec!["/bin/true".to_string()],
            timeout: Duration::from_secs(90),
            output_files: vec!["out.txt".to_string()],
            output_directories: vec![],
            working_directory: Some("pkg".to_string()),
            environment_variables: vec![("LANG".to_string(), "C".to_string())],
            network: NetworkPolicy::Off,
            limits: ResourceLimits {
                cpu_millicores: 1500,
                memory_bytes: 4 << 30,
            },
            do_not_cache: true,
            tenant: Tenant::parse("acme").unwrap(),
        });

        let (execution_id, action) = adopted_action(wire, None).unwrap();
        assert_eq!(execution_id, "exec-42");
        assert_eq!(action.action_digest, action_digest);
        assert_eq!(action.input_root_digest, Some(input_root));
        assert_eq!(action.command, vec!["/bin/true".to_string()]);
        assert_eq!(action.timeout, Duration::from_secs(90));
        assert_eq!(action.working_directory.as_deref(), Some("pkg"));
        assert_eq!(action.network, NetworkPolicy::Off);
        assert!(action.do_not_cache);
        assert_eq!(action.tenant.as_str(), "acme");
        assert_eq!(
            action.limits,
            ResourceLimits {
                cpu_millicores: 1500,
                memory_bytes: 4 << 30,
            }
        );
    }

    #[test]
    fn an_assignment_without_a_parsable_action_digest_is_not_adopted() {
        let wire = ProtoWorkAssignment {
            execution_id: "exec-42".to_string(),
            action_digest: Some(Digest {
                hash: "not-a-digest".to_string(),
                size_bytes: 0,
            }),
            ..Default::default()
        };
        assert!(adopted_action(wire, None).is_none());
    }

    #[test]
    fn a_worker_bound_to_a_tenant_adopts_only_that_tenants_executions() {
        let wire = |tenant: &str| ProtoWorkAssignment {
            execution_id: "exec-42".to_string(),
            action_digest: Some(Digest {
                hash: "a".repeat(64),
                size_bytes: 142,
            }),
            tenant: tenant.to_string(),
            ..Default::default()
        };
        let acme = Tenant::parse("acme").unwrap();

        assert!(adopted_action(wire("acme"), Some(&acme)).is_some());
        assert!(adopted_action(wire("globex"), Some(&acme)).is_none());
        assert!(adopted_action(wire(""), Some(&acme)).is_none());
        assert!(adopted_action(wire("globex"), None).is_some());
        assert!(adopted_action(wire(""), None).is_some());
    }

    mod stream {
        use super::*;
        use rbe_execution::engine::ResultRecorder;
        use rbe_execution::results::ResultsStore;
        use rbe_execution::scheduler::MultiLevelScheduler;
        use rbe_execution::state_machine::{
            ExecutionStage, ExecutionStateMachine, OperationId, StateMachineManager,
        };
        use rbe_proto::build::bazel::remote::execution::v2::ExecuteResponse;
        use rbe_proto::ferris::rbe::worker::worker_service_client::WorkerServiceClient;
        use tonic::transport::Channel;

        /// The exit code of every result the engine recorded, in order.
        #[derive(Default)]
        struct ExitCodes(std::sync::Mutex<Vec<i32>>);

        #[async_trait::async_trait]
        impl ResultRecorder for ExitCodes {
            async fn record(
                &self,
                _action: Option<&ExecutableAction>,
                _state_machine: &ExecutionStateMachine,
                result: &ExecutionResult,
            ) -> ExecuteResponse {
                self.0.lock().unwrap().push(result.exit_code);
                ExecuteResponse::default()
            }
        }

        struct Server {
            client: WorkerServiceClient<Channel>,
            registry: Arc<WorkerRegistry>,
            states: Arc<StateMachineManager>,
            recorded: Arc<ExitCodes>,
        }

        impl Server {
            async fn start() -> Self {
                let registry = Arc::new(WorkerRegistry::new());
                let states = Arc::new(StateMachineManager::new());
                let recorded = Arc::new(ExitCodes::default());
                let engine = Arc::new(ExecutionEngine::new(
                    Arc::new(MultiLevelScheduler::new()),
                    registry.clone(),
                    states.clone(),
                    Arc::new(ResultsStore::new()),
                    recorded.clone(),
                ));
                engine.clone().spawn();
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let incoming =
                    tonic::transport::server::TcpIncoming::from_listener(listener, true, None)
                        .unwrap();
                tokio::spawn(
                    tonic::transport::Server::builder()
                        .add_service(
                            WorkerServiceImpl::new(registry.clone(), engine).into_service(),
                        )
                        .serve_with_incoming(incoming),
                );
                let client = WorkerServiceClient::connect(format!("http://{address}"))
                    .await
                    .unwrap();
                Self {
                    client,
                    registry,
                    states,
                    recorded,
                }
            }

            async fn open(&self) -> Stream {
                let (tx, rx) = mpsc::channel(16);
                let inbound = self
                    .client
                    .clone()
                    .stream_work(ReceiverStream::new(rx))
                    .await
                    .unwrap()
                    .into_inner();
                Stream { tx, inbound }
            }

            async fn stage(&self, operation: u64) -> ExecutionStage {
                self.states
                    .get_machine(OperationId(operation))
                    .unwrap()
                    .current_state()
                    .await
            }

            async fn wait_for_stage(&self, operation: u64, stage: ExecutionStage) {
                for _ in 0..200 {
                    if self.stage(operation).await == stage {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                panic!("operation {operation} never reached {stage}");
            }

            fn state_of(&self, worker_id: &str) -> Option<String> {
                self.registry
                    .snapshot()
                    .into_iter()
                    .find(|w| w.worker_id == worker_id)
                    .map(|w| w.state)
            }
        }

        struct Stream {
            tx: mpsc::Sender<WorkerMessage>,
            inbound: Streaming<ServerMessage>,
        }

        impl Stream {
            async fn send(&self, payload: worker_message::Payload) {
                self.tx
                    .send(WorkerMessage {
                        payload: Some(payload),
                    })
                    .await
                    .unwrap();
            }

            /// Registers `worker_id` still running the operations `running`
            /// and waits for the acknowledgement.
            async fn register(&mut self, worker_id: &str, running: &[u64]) {
                self.send(registration(worker_id, running)).await;
                match self.inbound.message().await.unwrap().unwrap().payload {
                    Some(server_message::Payload::Ack(ack)) => assert!(ack.accepted),
                    other => panic!("expected an acknowledgement, got {other:?}"),
                }
            }

            /// Registers again, which the server refuses by closing the
            /// stream, and returns that status: everything sent before has
            /// been handled by then.
            async fn close_by_registering_again(mut self) -> Status {
                self.send(registration("again", &[])).await;
                loop {
                    match self.inbound.message().await {
                        Ok(Some(_)) => {}
                        Ok(None) => panic!("the stream ended without a status"),
                        Err(status) => return status,
                    }
                }
            }
        }

        fn registration(worker_id: &str, running: &[u64]) -> worker_message::Payload {
            worker_message::Payload::Registration(WorkerRegistration {
                worker_id: worker_id.to_string(),
                running: running
                    .iter()
                    .map(|&operation| assignment(operation))
                    .collect(),
                ..Default::default()
            })
        }

        fn assignment(operation: u64) -> ProtoWorkAssignment {
            let hash = format!("{operation:064x}");
            convert_assignment(WorkAssignment {
                execution_id: format!("exec-{operation}"),
                action_digest: Some(DigestInfo::new(&hash, 10).unwrap().to_string()),
                input_root_digest: None,
                command: vec!["/bin/true".to_string()],
                timeout: Duration::from_secs(60),
                output_files: vec![],
                output_directories: vec![],
                working_directory: None,
                environment_variables: vec![],
                network: NetworkPolicy::WorkerDefault,
                limits: ResourceLimits::default(),
                do_not_cache: true,
                tenant: Tenant::shared(),
            })
        }

        fn result(worker_id: &str, operation: u64, exit_code: i32) -> worker_message::Payload {
            worker_message::Payload::Result(ProtoExecutionResult {
                worker_id: worker_id.to_string(),
                execution_id: format!("exec-{operation}"),
                exit_code,
                ..Default::default()
            })
        }

        fn draining(worker_id: &str) -> worker_message::Payload {
            worker_message::Payload::Heartbeat(WorkerHeartbeat {
                worker_id: worker_id.to_string(),
                state: worker_heartbeat::State::Draining as i32,
                ..Default::default()
            })
        }

        #[tokio::test]
        async fn a_worker_cannot_report_or_drain_for_another() {
            let server = Server::start().await;
            let mut a = server.open().await;
            a.register("a", &[1]).await;
            assert_eq!(server.stage(1).await, ExecutionStage::Assigned);

            let mut b = server.open().await;
            b.register("b", &[]).await;
            b.send(result("a", 1, 7)).await;
            b.send(draining("a")).await;
            assert_eq!(
                b.close_by_registering_again().await.code(),
                tonic::Code::FailedPrecondition
            );

            assert_eq!(server.stage(1).await, ExecutionStage::Assigned);
            assert_ne!(server.state_of("a").as_deref(), Some("draining"));
            a.send(result("a", 1, 0)).await;
            server.wait_for_stage(1, ExecutionStage::Completed).await;
            assert_eq!(*server.recorded.0.lock().unwrap(), vec![0]);
        }

        #[tokio::test]
        async fn a_running_execution_not_adopted_holds_its_slot_until_its_result() {
            let server = Server::start().await;
            let mut a = server.open().await;
            let mut unreadable = assignment(2);
            unreadable.action_digest.as_mut().unwrap().hash = "not a digest".into();
            a.send(worker_message::Payload::Registration(WorkerRegistration {
                worker_id: "a".into(),
                running: vec![assignment(1), unreadable],
                ..Default::default()
            }))
            .await;
            match a.inbound.message().await.unwrap().unwrap().payload {
                Some(server_message::Payload::Ack(ack)) => assert!(ack.accepted),
                other => panic!("expected an acknowledgement, got {other:?}"),
            }
            let running = || {
                server
                    .registry
                    .snapshot()
                    .into_iter()
                    .find(|w| w.worker_id == "a")
                    .map(|w| w.running)
            };
            assert_eq!(server.stage(1).await, ExecutionStage::Assigned);
            assert_eq!(
                running(),
                Some(2),
                "the worker still runs the execution the server did not adopt"
            );

            a.send(result("a", 2, 0)).await;
            for _ in 0..200 {
                if running() == Some(1) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(running(), Some(1), "its result did not free the slot");
            assert_eq!(server.stage(1).await, ExecutionStage::Assigned);
            assert!(server.recorded.0.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn what_a_stream_sends_before_registering_is_ignored() {
            let server = Server::start().await;
            let mut a = server.open().await;
            a.register("a", &[1]).await;

            let mut c = server.open().await;
            c.send(result("a", 1, 7)).await;
            c.send(draining("a")).await;
            c.register("c", &[]).await;
            c.close_by_registering_again().await;

            assert_eq!(server.stage(1).await, ExecutionStage::Assigned);
            assert_ne!(server.state_of("a").as_deref(), Some("draining"));
            a.send(result("a", 1, 0)).await;
            server.wait_for_stage(1, ExecutionStage::Completed).await;
            assert_eq!(*server.recorded.0.lock().unwrap(), vec![0]);
        }

        #[tokio::test]
        async fn a_worker_that_reconnects_keeps_what_it_runs_when_its_old_stream_ends() {
            let server = Server::start().await;
            let mut old = server.open().await;
            old.register("a", &[1, 2]).await;

            let mut new = server.open().await;
            new.register("a", &[1]).await;
            server.wait_for_stage(2, ExecutionStage::Queued).await;
            old.close_by_registering_again().await;
            tokio::time::sleep(Duration::from_millis(200)).await;

            assert_eq!(server.stage(1).await, ExecutionStage::Assigned);
            new.send(draining("a")).await;
            for _ in 0..200 {
                if server.state_of("a").as_deref() == Some("draining") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(server.state_of("a").as_deref(), Some("draining"));
            assert_eq!(server.stage(1).await, ExecutionStage::Assigned);
        }
    }
}
