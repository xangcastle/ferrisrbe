//! FerrisRBE execution worker.
//!
//! Holds a bidirectional gRPC stream to the scheduler, registers its
//! capabilities, and executes up to `MAX_CONCURRENT` [`WorkAssignment`]s at
//! once, each in its own directory
//! under `WORKDIR`: the input root is materialized from the CAS, the command
//! runs in the action's working directory with exactly the action's
//! environment, bounded by its timeout and cancellable by the server, and its
//! outputs are uploaded back to the CAS whatever the exit code. The worker's
//! container is the isolation boundary: any program, including system tools
//! such as `/bin/bash`, may run. With `FERRIS_WORKER_SANDBOX=bwrap` each action
//! also runs in a sandbox of its own (see [`process::Sandbox`]). A lost stream is re-established with jittered
//! exponential backoff (see [`connection`]). What runs when the
//! stream drops keeps running: the next registration reports it, so a new
//! leader adopts it instead of running it again, and its results follow.

use rbe_core::exec_path::{self, ExecPathError};
use rbe_core::grpc_credentials::{with_tls, BearerAuth};
use rbe_core::output_limits::{inline_output_threshold, max_capture_size};
use rbe_core::types::DigestInfo;
use rbe_proto as proto;
use rbe_storage::cas::backends::{DiskBackend, GrpcCasBackend};
use rbe_storage::cas::{CasBackend, CasError};
use rbe_worker::action_user::{self, ActionUser, ActionUsers};
use rbe_worker::cgroup::{self, ActionCgroup, Delegation};
use rbe_worker::materializer::{MaterializedRoot, Materializer, MaterializerConfig};
use rbe_worker::output_uploader::{OutputUploader, UploaderConfig};
use rbe_worker::process::{self, Captured, ProcessSpec, Termination, DEFAULT_PATH};

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::{mpsc, oneshot};
use tonic::transport::Channel;
use tracing::{debug, error, info, warn};

use proto::ferris::rbe::worker::worker_service_client::WorkerServiceClient;
use proto::ferris::rbe::worker::{
    server_message, worker_heartbeat, worker_message, Digest,
    ExecutionResult as ProtoExecutionResult, InputGroup as ProtoInputGroup,
    InputStats as ProtoInputStats, NetworkAccess, OutputDirectory, OutputFile, OutputSymlink,
    PhaseTimestamps, ServerMessage, WorkAssignment, WorkerCapabilities, WorkerHeartbeat,
    WorkerMessage, WorkerRegistration,
};

mod connection;

use connection::{Connection, ConnectionConfig};

/// The input counts of a materialized root as the server receives them,
/// with the age of the blob cache that served them.
fn proto_input_stats(root: &MaterializedRoot, cache_since: SystemTime) -> ProtoInputStats {
    ProtoInputStats {
        files: root.file_count as u64,
        bytes: root.input_bytes,
        cached_files: root.cached_files as u64,
        downloaded_bytes: root.bytes_downloaded,
        cache_age_secs: cache_since.elapsed().map_or(0, |age| age.as_secs()),
        groups: root
            .input_groups
            .iter()
            .map(|g| ProtoInputGroup {
                name: g.name.clone(),
                files: g.files,
                bytes: g.bytes,
            })
            .collect(),
    }
}

/// Timeout of an assignment that carries none.
const DEFAULT_ACTION_TIMEOUT: Duration = Duration::from_secs(300);

/// Interval of the connection statistics log line.
const STATS_INTERVAL: Duration = Duration::from_secs(60);

/// Default of `FERRIS_DRAIN_TIMEOUT_SECS`: under the two-minute EC2 spot
/// interruption notice, with room for the pod's grace period.
const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(90);

/// Default of `FERRIS_WORKER_CACHE_MAX_GB`, the size budget of the local blob
/// cache in GiB.
const DEFAULT_CACHE_MAX_GB: u64 = 100;

/// Default `FERRIS_WORKER_CGROUP_RESERVE_MB`.
const DEFAULT_CGROUP_RESERVE_MB: u64 = 1024;

/// Directory of the local blob cache under `WORKDIR`.
const BLOB_CACHE_DIR: &str = "blob-cache";

/// The unbounded cache of earlier workers, in another layout; removed at
/// startup so it never counts against the volume.
const LEGACY_CACHE_DIR: &str = "cas-cache";

/// Worker settings, read from the environment once at startup.
struct ResilientWorkerConfig {
    /// `WORKER_ID`, else `HOSTNAME`, else a random `worker-<uuid>`.
    worker_id: String,
    /// `SERVER_ENDPOINT`: the scheduler's gRPC address.
    server_endpoint: String,
    /// `WORKER_TYPE`, reported at registration.
    worker_type: String,
    /// `CAS_ENDPOINT`: the CAS inputs are read from and outputs written to.
    cas_endpoint: String,
    /// `WORKER_LABELS`, comma-separated `key=value` pairs; by default the
    /// [`host_labels`] of the machine the worker runs on.
    labels: Vec<String>,
    /// `MAX_CONCURRENT`: executions the worker accepts at once.
    max_concurrent: usize,
    /// `WORKDIR`: root of the CAS cache and of every execution directory.
    workdir: String,
    /// `FERRIS_WORKER_TOKEN`: bearer token presented to the server and the CAS,
    /// which a server with gRPC authentication requires; none when unset.
    auth: BearerAuth,
    connection_config: ConnectionConfig,
    /// `FERRIS_DRAIN_TIMEOUT_SECS`: how long a SIGTERM waits for the assignments
    /// the worker holds before it disconnects and the server requeues them.
    drain_timeout: Duration,
    /// `FERRIS_WORKER_CACHE_MAX_GB`: size budget of the local blob cache, in
    /// GiB; least recently used blobs are evicted past it. `0` is unbounded.
    cache_max_gb: u64,
    /// `FERRIS_WORKER_NETWORK`: `on` (the default) or `off`, the network access
    /// of an action whose platform sets no `Network` property.
    network_by_default: bool,
    /// `FERRIS_WORKER_SANDBOX`: `off` (the default) or `bwrap`, which runs every
    /// action under the `bwrap` found on `PATH`.
    sandbox: Option<PathBuf>,
    /// `FERRIS_WORKER_CGROUPS`: `off` (the default), `auto` or `required`; see
    /// [`cgroup`].
    cgroups: cgroup::Mode,
    /// `FERRIS_WORKER_CGROUP_RESERVE_MB`: memory of the container kept for the
    /// worker itself, out of the actions' share.
    cgroup_reserve_bytes: u64,
}

impl ResilientWorkerConfig {
    fn from_env() -> anyhow::Result<Self> {
        let worker_id = rbe_core::env::non_empty("FERRIS_WORKER_ID")
            .or_else(|| std::env::var("HOSTNAME").ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("worker-{}", uuid::Uuid::new_v4()));

        let connection_config = ConnectionConfig::from_env();

        let auth = BearerAuth::from_env("FERRIS_WORKER_TOKEN")
            .map_err(|e| anyhow::anyhow!("FERRIS_WORKER_TOKEN: {e}"))?;
        let network_by_default = match rbe_core::env::var("FERRIS_WORKER_NETWORK").as_deref() {
            Err(_) | Ok("on") => true,
            Ok("off") => false,
            Ok(other) => anyhow::bail!("FERRIS_WORKER_NETWORK must be on or off, not {other:?}"),
        };
        let sandbox = match rbe_core::env::var("FERRIS_WORKER_SANDBOX").as_deref() {
            Err(_) | Ok("off") => None,
            Ok("bwrap") => {
                Some(find_on_path("bwrap").ok_or_else(|| {
                    anyhow::anyhow!("FERRIS_WORKER_SANDBOX=bwrap: no bwrap on PATH")
                })?)
            }
            Ok(other) => anyhow::bail!("FERRIS_WORKER_SANDBOX must be off or bwrap, not {other:?}"),
        };

        let cgroups =
            cgroup::Mode::parse(rbe_core::env::var("FERRIS_WORKER_CGROUPS").ok().as_deref())
                .map_err(anyhow::Error::msg)?;
        let cgroup_reserve_bytes = rbe_core::env::parsed_or::<u64>(
            "FERRIS_WORKER_CGROUP_RESERVE_MB",
            DEFAULT_CGROUP_RESERVE_MB,
        ) << 20;

        Ok(Self {
            worker_id,
            server_endpoint: rbe_core::env::var("FERRIS_SERVER_ENDPOINT")
                .unwrap_or_else(|_| "http://rbe-server:9092".to_string()),
            worker_type: rbe_core::env::var("FERRIS_WORKER_TYPE")
                .unwrap_or_else(|_| "default".to_string()),
            cas_endpoint: rbe_core::env::var("FERRIS_CAS_ENDPOINT")
                .unwrap_or_else(|_| "http://rbe-cache:9094".to_string()),
            labels: rbe_core::env::var("FERRIS_WORKER_LABELS")
                .map(|s| s.split(',').map(|s| s.to_string()).collect())
                .unwrap_or_else(|_| host_labels(std::env::consts::OS, std::env::consts::ARCH)),
            max_concurrent: rbe_core::env::parsed_or("FERRIS_MAX_CONCURRENT", 4),
            workdir: rbe_core::env::var("FERRIS_WORKDIR")
                .unwrap_or_else(|_| "/workspace".to_string()),
            auth,
            connection_config,
            drain_timeout: rbe_core::env::parsed("FERRIS_DRAIN_TIMEOUT_SECS")
                .map(Duration::from_secs)
                .unwrap_or(DEFAULT_DRAIN_TIMEOUT),
            cache_max_gb: rbe_core::env::parsed_or(
                "FERRIS_WORKER_CACHE_MAX_GB",
                DEFAULT_CACHE_MAX_GB,
            ),
            network_by_default,
            sandbox,
            cgroups,
            cgroup_reserve_bytes,
        })
    }
}

/// The first file named `name` in a directory of the worker's `PATH`, as an
/// absolute path: an action's command runs from its own working directory.
fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .and_then(|path| path.canonicalize().ok())
}

/// Runs `/bin/true` in the sandbox, with and without network, so a worker
/// that cannot sandbox fails at startup instead of failing every action.
async fn check_sandbox(bwrap: &Path, workdir: &Path, user: Option<u32>) -> anyhow::Result<()> {
    let dir = workdir.join("sandbox-check");
    tokio::fs::create_dir_all(dir.join(".tmp")).await?;
    if let Some(user) = user {
        action_user::hand_over(&dir, user)?;
    }
    for isolate_network in [false, true] {
        let spec = ProcessSpec {
            program: "/bin/true".to_string(),
            args: Vec::new(),
            env: vec![("PATH".to_string(), DEFAULT_PATH.to_string())],
            working_dir: dir.clone(),
            timeout: Duration::from_secs(30),
            isolate_network,
            sandbox: Some(process::Sandbox {
                bwrap: bwrap.to_path_buf(),
                writable: dir.clone(),
                tmp: dir.join(".tmp"),
                user,
            }),
            stdout_path: dir.with_extension("stdout"),
            stderr_path: dir.with_extension("stderr"),
            capture_limit: 64 * 1024,
            cgroup_procs: None,
        };
        let outcome = process::run(spec, std::future::pending()).await?;
        if outcome.exit_code() != 0 {
            let stderr = outcome.stderr.read().await.unwrap_or_default();
            anyhow::bail!(
                "{} cannot sandbox an action (network isolated: {isolate_network}): {}",
                bwrap.display(),
                String::from_utf8_lossy(&stderr).trim()
            );
        }
    }
    let _ = tokio::fs::remove_dir_all(&dir).await;
    for stream in ["stdout", "stderr"] {
        let _ = tokio::fs::remove_file(dir.with_extension(stream)).await;
    }
    Ok(())
}

/// The assignments this worker started and has not reported yet, kept
/// across connections: they keep running when the stream drops, the next
/// registration lists them for the leader to adopt, and their results go up
/// the next stream.
struct Executions {
    started: HashMap<String, WorkAssignment>,
    cancels: HashMap<String, oneshot::Sender<()>>,
    results_tx: mpsc::UnboundedSender<ProtoExecutionResult>,
    results_rx: mpsc::UnboundedReceiver<ProtoExecutionResult>,
    /// Results that finished while no stream could take them.
    unsent: Vec<ProtoExecutionResult>,
}

impl Executions {
    fn new() -> Self {
        let (results_tx, results_rx) = mpsc::unbounded_channel();
        Self {
            started: HashMap::new(),
            cancels: HashMap::new(),
            results_tx,
            results_rx,
            unsent: Vec::new(),
        }
    }

    fn start(&mut self, worker: &Arc<ResilientRbeWorker>, assignment: WorkAssignment) {
        let (cancel_tx, cancel_rx) = oneshot::channel();
        self.cancels
            .insert(assignment.execution_id.clone(), cancel_tx);
        self.started
            .insert(assignment.execution_id.clone(), assignment.clone());
        let worker = worker.clone();
        let results = self.results_tx.clone();
        tokio::spawn(async move {
            let _ = results.send(worker.execute_assignment(assignment, cancel_rx).await);
        });
    }

    fn cancel(&mut self, execution_id: &str) {
        match self.cancels.remove(execution_id) {
            Some(cancel) => {
                let _ = cancel.send(());
            }
            None => debug!("Cancel for {} matches no running assignment", execution_id),
        }
    }

    /// Marks `execution_id` reported to the leader.
    fn reported(&mut self, execution_id: &str) {
        self.started.remove(execution_id);
        self.cancels.remove(execution_id);
    }
}

struct ResilientRbeWorker {
    config: ResilientWorkerConfig,
    connection: Arc<Connection>,
    materializer: Arc<Materializer>,
    output_uploader: Arc<OutputUploader>,
    /// Set on SIGTERM; heartbeats then report `DRAINING`.
    draining: Arc<AtomicBool>,
    /// The actions' cgroups, when `FERRIS_WORKER_CGROUPS` set them up.
    cgroups: Option<Arc<Delegation>>,
    /// The uids of the running sandboxed actions, when the worker is root.
    action_users: Option<ActionUsers>,
    /// When the blob cache directory was created: a worker restarted in
    /// the same pod keeps the cache it had.
    cache_since: SystemTime,
}

/// When `dir` was created, or now if it does not exist yet or the file
/// system does not record it.
fn created_or_now(dir: &Path) -> SystemTime {
    std::fs::metadata(dir)
        .and_then(|metadata| metadata.created())
        .unwrap_or_else(|_| SystemTime::now())
}

impl ResilientRbeWorker {
    async fn new(
        config: ResilientWorkerConfig,
        cgroups: Option<Arc<Delegation>>,
        action_users: Option<ActionUsers>,
    ) -> anyhow::Result<Self> {
        let connection = Arc::new(Connection::new(config.connection_config.clone()));

        let workdir = PathBuf::from(&config.workdir);
        remove_legacy_cache(workdir.join(LEGACY_CACHE_DIR));
        let cache_since = created_or_now(&workdir.join(BLOB_CACHE_DIR));
        let blob_cache = Arc::new(
            DiskBackend::with_max_size(workdir.join(BLOB_CACHE_DIR), config.cache_max_gb)
                .await?
                .without_fsync(),
        );
        warm_up_blob_cache(blob_cache.clone());

        let cas_backend: Arc<dyn CasBackend> =
            Arc::new(GrpcCasBackend::new(&config.cas_endpoint, config.auth.clone()).await?);
        let materializer = Arc::new(Materializer::new(
            cas_backend.clone(),
            blob_cache,
            MaterializerConfig::default(),
        ));
        let output_uploader = Arc::new(OutputUploader::new(cas_backend, UploaderConfig::default()));

        Ok(Self {
            config,
            connection,
            materializer,
            output_uploader,
            draining: Arc::new(AtomicBool::new(false)),
            cgroups,
            action_users,
            cache_since,
        })
    }

    /// Serves the scheduler until `max_reconnect_attempts` consecutive
    /// connections fail, or until a SIGTERM drains it.
    async fn run(self: &Arc<Self>) -> anyhow::Result<()> {
        let mut sigterm = signal(SignalKind::terminate())?;
        info!("Worker ID: {}", self.config.worker_id);
        info!("Server: {}", self.config.server_endpoint);
        info!("CAS: {}", self.config.cas_endpoint);
        info!(
            "Network by default: {}",
            if self.config.network_by_default {
                "on"
            } else {
                "off"
            }
        );

        let mut executions = Executions::new();
        let mut drain_deadline = None;

        loop {
            match self
                .connect_and_work(&mut sigterm, &mut executions, &mut drain_deadline)
                .await
            {
                Ok(_) => info!("Work loop completed normally"),
                Err(e) => error!("Work loop error: {}", e),
            }

            if let Some(deadline) = drain_deadline {
                if executions.started.is_empty() {
                    info!("Drained, shutting down");
                    return Ok(());
                }
                if tokio::time::Instant::now() >= deadline {
                    warn!(
                        "Drain timed out with {} running assignments; the server requeues them",
                        executions.started.len()
                    );
                    return Ok(());
                }
                info!(
                    "Stream lost while draining {} running assignments; reconnecting to report them",
                    executions.started.len()
                );
            }

            if self.connection.is_max_reconnect_exceeded() {
                self.connection
                    .record_failed("max reconnection attempts exceeded");
                return Err(anyhow::anyhow!("Max reconnection attempts exceeded"));
            }

            let delay = self.connection.begin_reconnect_attempt();
            let delay = drain_deadline.map_or(delay, |deadline| {
                delay.min(deadline.saturating_duration_since(tokio::time::Instant::now()))
            });
            info!("Reconnecting in {:?}...", delay);
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                _ = sigterm.recv(), if drain_deadline.is_none() => {
                    self.begin_drain(executions.started.len(), &mut drain_deadline);
                    if executions.started.is_empty() {
                        info!("SIGTERM while disconnected with nothing running, shutting down");
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Starts draining: the worker reports `DRAINING` from now on, so the
    /// server stops assigning to it, and keeps running what it holds until
    /// `drain_timeout`.
    fn begin_drain(&self, running: usize, drain_deadline: &mut Option<tokio::time::Instant>) {
        info!(
            "SIGTERM: draining {} running assignments for up to {:?}",
            running, self.config.drain_timeout
        );
        self.draining.store(true, Ordering::Release);
        *drain_deadline = Some(tokio::time::Instant::now() + self.config.drain_timeout);
    }

    /// One connection: opens the stream, registers with what `executions`
    /// still runs, sends the results that waited for a stream, then serves
    /// assignments until the stream ends or fails. Assignments received but
    /// not started yet are dropped with the stream; the client resubmits them.
    ///
    /// On SIGTERM the worker reports `DRAINING`, so the server stops
    /// assigning to it, and keeps running what it holds. It disconnects once
    /// that is done or after `drain_timeout`; the server requeues whatever is
    /// left when the stream drops. `drain_deadline` outlives the connection:
    /// a stream lost while draining (a server rollout) is reopened to report
    /// what still runs, and a draining worker says so right after
    /// registering.
    async fn connect_and_work(
        self: &Arc<Self>,
        sigterm: &mut Signal,
        executions: &mut Executions,
        drain_deadline: &mut Option<tokio::time::Instant>,
    ) -> anyhow::Result<()> {
        self.connection.begin_connecting();

        let channel = self.create_channel().await.inspect_err(|e| {
            error!("Channel creation failed: {:?}", e);
        })?;

        let mut client =
            WorkerServiceClient::with_interceptor(channel.clone(), self.config.auth.clone());
        let (tx, rx) = mpsc::channel(100);
        let outbound = tokio_stream::wrappers::ReceiverStream::new(rx);
        let mut inbound = client.stream_work(outbound).await?.into_inner();

        tx.send(self.registration(executions.started.values().cloned().collect()))
            .await?;
        info!(
            "Sent registration to server with {} running assignments",
            executions.started.len()
        );
        if drain_deadline.is_some() {
            tx.send(self.heartbeat()).await?;
        }
        for result in std::mem::take(&mut executions.unsent) {
            let execution_id = result.execution_id.clone();
            tx.send(result_message(result)).await?;
            executions.reported(&execution_id);
        }

        self.connection.record_connected();

        let heartbeat_handle = self.start_heartbeat(tx.clone());
        let metrics_handle = self.start_metrics_reporter();
        let this = self;
        let capacity = this.config.max_concurrent.max(1);
        let mut pending: VecDeque<WorkAssignment> = VecDeque::new();

        loop {
            while executions.started.len() < capacity {
                let Some(assignment) = pending.pop_front() else {
                    break;
                };
                executions.start(this, assignment);
            }

            tokio::select! {
                msg = inbound.message() => {
                    match msg {
                        Ok(Some(server_msg)) => match this.handle_server_message(server_msg) {
                            Some(ServerEvent::Assignment(assignment)) => pending.push_back(*assignment),
                            Some(ServerEvent::Cancel(cancelled)) => executions.cancel(&cancelled),
                            None => {}
                        },
                        Ok(None) => {
                            info!("Server closed connection gracefully");
                            this.connection
                                .record_disconnected("Server closed connection");
                            break;
                        }
                        Err(e) => {
                            this.log_stream_error(&e);
                            this.connection
                                .record_disconnected(&format!("Receive error: {}", e));
                            break;
                        }
                    }
                }

                Some(result) = executions.results_rx.recv() => {
                    let execution_id = result.execution_id.clone();
                    if let Err(unsent) = tx.send(result_message(result)).await {
                        error!("Failed to send result to server; it goes up the next stream");
                        if let Some(worker_message::Payload::Result(result)) = unsent.0.payload {
                            executions.unsent.push(result);
                        }
                        break;
                    }
                    executions.reported(&execution_id);
                }

                _ = sigterm.recv(), if drain_deadline.is_none() => {
                    this.begin_drain(executions.started.len() + pending.len(), drain_deadline);
                    if tx.send(this.heartbeat()).await.is_err() {
                        break;
                    }
                }

                _ = sleep_until_deadline(*drain_deadline), if drain_deadline.is_some() => {
                    warn!(
                        "Drain timed out with {} running and {} queued assignments; the server requeues them",
                        executions.started.len(),
                        pending.len()
                    );
                    break;
                }
            }

            if drain_deadline.is_some() && executions.started.is_empty() && pending.is_empty() {
                break;
            }
        }

        heartbeat_handle.abort();
        metrics_handle.abort();
        if drain_deadline.is_some() {
            drop(tx);
            wait_for_server_close(&mut inbound).await;
        }
        Ok(())
    }

    fn registration(&self, running: Vec<WorkAssignment>) -> WorkerMessage {
        WorkerMessage {
            payload: Some(worker_message::Payload::Registration(WorkerRegistration {
                worker_id: self.config.worker_id.clone(),
                worker_type: self.config.worker_type.clone(),
                labels: self.config.labels.clone(),
                capabilities: Some(WorkerCapabilities {
                    memory_mb: 4096,
                    cpu_millicores: 2000,
                    max_concurrent: self.config.max_concurrent as i32,
                }),
                running,
            })),
        }
    }

    /// Logs a receive error. HTTP/2 protocol errors also log the heartbeat
    /// period: an intermediary resets a stream idle for longer than its own
    /// timeout.
    fn log_stream_error(&self, e: &tonic::Status) {
        error!("gRPC error receiving message: {}", e);

        let message = e.to_string();
        if message.contains("h2 protocol error") || message.contains("error reading a body") {
            error!(
                "HTTP/2 protocol error: an idle timeout below the {}s heartbeat or a message over the size limit",
                self.config.connection_config.keepalive_interval_secs
            );
        }
    }

    async fn create_channel(&self) -> anyhow::Result<Channel> {
        let config = &self.config.connection_config;
        info!(
            "Creating gRPC channel to {}...",
            self.config.server_endpoint
        );

        let endpoint = tonic::transport::Endpoint::from_shared(self.config.server_endpoint.clone())
            .inspect_err(|e| error!("Failed to parse endpoint: {}", e))?
            .connect_timeout(Duration::from_secs(config.connection_timeout_secs))
            .tcp_keepalive(Some(Duration::from_secs(config.tcp_keepalive_secs)))
            .tcp_nodelay(true)
            .keep_alive_while_idle(true)
            .http2_adaptive_window(true);
        let endpoint = with_tls(endpoint)?;

        info!(
            "Channel configuration: heartbeat={}s, tcp_keepalive={}s, connect_timeout={}s",
            config.keepalive_interval_secs,
            config.tcp_keepalive_secs,
            config.connection_timeout_secs
        );

        match endpoint.connect().await {
            Ok(channel) => {
                info!("Successfully connected to gRPC server");
                Ok(channel)
            }
            Err(e) => {
                error!("Failed to connect to gRPC server: {:?}", e);
                Err(e.into())
            }
        }
    }

    /// A heartbeat carrying `DRAINING` once a SIGTERM arrived, `IDLE`
    /// otherwise (the server keeps its own slot accounting).
    fn heartbeat(&self) -> WorkerMessage {
        heartbeat_message(
            &self.config.worker_id,
            self.draining.load(Ordering::Acquire),
        )
    }

    /// Sends a heartbeat every `FERRIS_KEEPALIVE_INTERVAL_SECS` while the
    /// connection is operational, until the stream's sender closes.
    fn start_heartbeat(&self, tx: mpsc::Sender<WorkerMessage>) -> tokio::task::AbortHandle {
        let connection = self.connection.clone();
        let worker_id = self.config.worker_id.clone();
        let draining = self.draining.clone();

        tokio::spawn(async move {
            loop {
                tokio::time::sleep(connection.keepalive_interval()).await;

                if !connection.is_operational() {
                    continue;
                }

                let heartbeat = heartbeat_message(&worker_id, draining.load(Ordering::Acquire));
                if tx.send(heartbeat).await.is_err() {
                    break;
                }
            }
        })
        .abort_handle()
    }

    fn start_metrics_reporter(&self) -> tokio::task::AbortHandle {
        let connection = self.connection.clone();

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(STATS_INTERVAL);
            loop {
                interval.tick().await;
                info!(
                    "Connection stats: keepalive={}s, reconnects={}",
                    connection.keepalive_interval().as_secs(),
                    connection.reconnections()
                );
            }
        })
        .abort_handle()
    }

    /// What one server message asks the run loop to do, if anything. It never
    /// waits: the loop that drains assignments is the one handling the message,
    /// so a bounded hand-off here would deadlock on a burst larger than it.
    fn handle_server_message(&self, msg: ServerMessage) -> Option<ServerEvent> {
        match msg.payload {
            Some(server_message::Payload::Ack(ack)) => info!("Server ACK: {}", ack.message),
            Some(server_message::Payload::Assignment(assignment)) => {
                info!("Received assignment: {}", assignment.execution_id);
                return Some(ServerEvent::Assignment(Box::new(assignment)));
            }
            Some(server_message::Payload::Cancel(cancel)) => {
                info!("Received cancel for execution: {}", cancel.execution_id);
                return Some(ServerEvent::Cancel(cancel.execution_id));
            }
            None => warn!("Received empty server message"),
        }
        None
    }

    /// A result for an action that could not run: `error` carries `stderr`,
    /// with exit code `-1` and no outputs.
    fn failed_result(
        &self,
        execution_id: String,
        started: Instant,
        mut timestamps: PhaseTimestamps,
        stderr: String,
    ) -> ProtoExecutionResult {
        timestamps.worker_completed_ms = now_ms();
        ProtoExecutionResult {
            execution_id,
            worker_id: self.config.worker_id.clone(),
            exit_code: -1,
            stdout: vec![],
            error: stderr.clone(),
            timed_out: false,
            stderr: stderr.into_bytes(),
            output_digests: vec![],
            output_files: vec![],
            output_directories: vec![],
            output_symlinks: vec![],
            execution_duration_ms: started.elapsed().as_millis() as i64,
            completed_at_ms: chrono::Utc::now().timestamp_millis(),
            timestamps: Some(timestamps),
            input_stats: None,
            stdout_digest: None,
            stderr_digest: None,
            missing_blobs: vec![],
        }
    }

    /// Runs one assignment in `WORKDIR/exec-<execution_id>` and reports its
    /// result. Infrastructure failures (execution directory, input root,
    /// spawn) surface as a failed result, never as an error that would drop
    /// the stream. Outputs are uploaded whatever the exit code, including
    /// after a timeout, but not after a cancellation.
    async fn execute_assignment(
        &self,
        assignment: WorkAssignment,
        cancel: oneshot::Receiver<()>,
    ) -> ProtoExecutionResult {
        let execution_id = assignment.execution_id.clone();
        let started = Instant::now();
        let mut timestamps = PhaseTimestamps {
            worker_start_ms: now_ms(),
            ..Default::default()
        };
        info!("Executing assignment {}", execution_id);

        let exec_dir = PathBuf::from(&self.config.workdir)
            .join(format!("exec-{}", execution_id.replace('/', "_")));
        if let Err(e) = tokio::fs::create_dir_all(&exec_dir).await {
            return self.failed_result(
                execution_id,
                started,
                timestamps,
                format!("Failed to create workdir: {}", e),
            );
        }

        let mut input_stats = None;
        if let Some(input_root_digest) = &assignment.input_root_digest {
            timestamps.input_fetch_start_ms = now_ms();
            let materialized = self
                .materialize_input_root(input_root_digest, &exec_dir)
                .await;
            timestamps.input_fetch_completed_ms = now_ms();
            match materialized {
                Ok(root) => input_stats = Some(proto_input_stats(&root, self.cache_since)),
                Err((stderr, missing_blobs)) => {
                    self.cleanup_execroot(&exec_dir).await;
                    let mut result = self.failed_result(execution_id, started, timestamps, stderr);
                    result.missing_blobs = missing_blobs;
                    return result;
                }
            }
        }

        let Some(program) = assignment.command.first().cloned() else {
            self.cleanup_execroot(&exec_dir).await;
            return self.failed_result(
                execution_id,
                started,
                timestamps,
                "Empty command".to_string(),
            );
        };
        let working_dir = match prepare_working_dir(&exec_dir, &assignment).await {
            Ok(dir) => dir,
            Err(e) => {
                self.cleanup_execroot(&exec_dir).await;
                return self.failed_result(execution_id, started, timestamps, e);
            }
        };
        let (home_dir, tmp_dir) = create_sandbox_dirs(&exec_dir).await;
        let user = match self.action_user(&exec_dir).await {
            Ok(user) => user,
            Err(e) => {
                self.cleanup_execroot(&exec_dir).await;
                return self.failed_result(
                    execution_id,
                    started,
                    timestamps,
                    format!("Failed to hand the execution directory to the action's uid: {e}"),
                );
            }
        };

        let isolate_network = !network_allowed(&assignment, self.config.network_by_default);
        let created = self.cgroups.as_ref().map(|cgroups| {
            cgroups.action(
                &cgroup::action_name(&execution_id),
                assignment.cpu_millicores,
                assignment.memory_bytes,
            )
        });
        let cgroup = match action_cgroup(self.config.cgroups, &execution_id, created) {
            Ok(cgroup) => cgroup,
            Err(e) => {
                self.cleanup_execroot(&exec_dir).await;
                return self.failed_result(execution_id, started, timestamps, e);
            }
        };
        let spec = ProcessSpec {
            program: program.clone(),
            args: assignment.command[1..].to_vec(),
            env: action_environment(&assignment, &home_dir, &tmp_dir),
            working_dir: working_dir.clone(),
            timeout: timeout_of(&assignment),
            isolate_network,
            sandbox: self.config.sandbox.as_ref().map(|bwrap| process::Sandbox {
                bwrap: bwrap.clone(),
                writable: exec_dir.clone(),
                tmp: tmp_dir.clone(),
                user: user.as_ref().map(ActionUser::uid),
            }),
            stdout_path: exec_dir.with_extension("stdout"),
            stderr_path: exec_dir.with_extension("stderr"),
            capture_limit: max_capture_size() as u64,
            cgroup_procs: cgroup.as_ref().map(ActionCgroup::procs_fd),
        };
        timestamps.execution_start_ms = now_ms();
        let run = process::run(spec, cancelled(cancel)).await;
        timestamps.execution_completed_ms = now_ms();
        let usage = match cgroup {
            Some(cgroup) => tokio::task::spawn_blocking(move || cgroup.finish())
                .await
                .unwrap_or_default(),
            None => cgroup::Usage::default(),
        };
        if let Some(line) = usage_line(
            &usage,
            assignment.action_digest.as_ref(),
            timestamps.execution_completed_ms - timestamps.execution_start_ms,
        ) {
            info!("Assignment {} usage: {}", execution_id, line);
        }
        let mut outcome = match run {
            Ok(outcome) => outcome,
            Err(e) => {
                self.cleanup_execroot(&exec_dir).await;
                return self.failed_result(
                    execution_id,
                    started,
                    timestamps,
                    if self.config.sandbox.is_some() {
                        format!("Failed to start {} under bwrap: {}", program, e)
                    } else if isolate_network {
                        format!("Failed to start {} without network: {}", program, e)
                    } else {
                        format!("Failed to start {}: {}", program, e)
                    },
                );
            }
        };
        info!(
            "Assignment {} ended: {:?} after {:?} (stdout {} of {} bytes, stderr {} of {} bytes)",
            execution_id,
            outcome.termination,
            outcome.duration,
            outcome.stdout.size,
            outcome.stdout.written,
            outcome.stderr.size,
            outcome.stderr.written
        );
        if usage.oom_kills > 0 {
            warn!(
                "Assignment {}: the OOM killer ended {} of its processes (peak {:?} bytes)",
                execution_id, usage.oom_kills, usage.memory_peak
            );
            append_notice(
                &mut outcome.stderr,
                &oom_notice(&usage, assignment.memory_bytes, self.cgroups.as_deref()),
            )
            .await;
        }
        let (stdout, stdout_digest) = self.stdio_result(&outcome.stdout).await;
        let (stderr, stderr_digest) = self.stdio_result(&outcome.stderr).await;

        let (output_files, output_directories, output_symlinks, upload_error) =
            match outcome.termination {
                Termination::Cancelled => (vec![], vec![], vec![], None),
                _ => {
                    timestamps.output_upload_start_ms = now_ms();
                    let uploaded = self
                        .upload_outputs(&exec_dir, &working_dir, &assignment)
                        .await;
                    timestamps.output_upload_completed_ms = now_ms();
                    uploaded
                }
            };
        self.cleanup_execroot(&exec_dir).await;
        timestamps.worker_completed_ms = now_ms();

        ProtoExecutionResult {
            execution_id,
            worker_id: self.config.worker_id.clone(),
            exit_code: outcome.exit_code(),
            timed_out: outcome.termination == Termination::TimedOut,
            error: if outcome.termination == Termination::Cancelled {
                "Cancelled by the server".to_string()
            } else {
                upload_error.unwrap_or_default()
            },
            stdout,
            stderr,
            stdout_digest,
            stderr_digest,
            output_digests: vec![],
            output_files,
            output_directories,
            output_symlinks,
            execution_duration_ms: started.elapsed().as_millis() as i64,
            completed_at_ms: chrono::Utc::now().timestamp_millis(),
            timestamps: Some(timestamps),
            input_stats,
            missing_blobs: vec![],
        }
    }

    /// A uid for the action about to run in `exec_dir`, which then owns it;
    /// `None` when actions run as the worker's uid.
    async fn action_user(&self, exec_dir: &Path) -> std::io::Result<Option<ActionUser>> {
        let Some(users) = &self.action_users else {
            return Ok(None);
        };
        let user = users.acquire();
        let (dir, uid) = (exec_dir.to_path_buf(), user.uid());
        tokio::task::spawn_blocking(move || action_user::hand_over(&dir, uid))
            .await
            .map_err(std::io::Error::other)??;
        Ok(Some(user))
    }

    /// Materializes the input root into `exec_dir`. The error is the stderr
    /// of the failed result, with the input the CAS no longer stores when that
    /// is why: an action never runs without all its inputs.
    async fn materialize_input_root(
        &self,
        input_root_digest: &Digest,
        exec_dir: &Path,
    ) -> Result<MaterializedRoot, (String, Vec<Digest>)> {
        let digest_info = DigestInfo::new(&input_root_digest.hash, input_root_digest.size_bytes)
            .map_err(|e| (format!("Invalid input_root_digest: {}", e), vec![]))?;

        let stats = self
            .materializer
            .materialize_directory_recursive(&digest_info, exec_dir)
            .await
            .map_err(|e| {
                let message = format!("Failed to materialize input root {}: {}", digest_info, e);
                warn!("{} in {}", message, exec_dir.display());
                let missing = match &e {
                    CasError::MissingBlob(blob) => vec![Digest {
                        hash: blob.hash_to_string(),
                        size_bytes: blob.size,
                    }],
                    _ => vec![],
                };
                (message, missing)
            })?;
        info!(
            "Materialized {} files ({} cached) and {} symlinks in {} directories",
            stats.file_count, stats.cached_files, stats.symlink_count, stats.dir_count
        );
        Ok(stats)
    }

    /// Uploads the declared outputs that exist. When any of them fails, the
    /// result carries no outputs and the reason as its error, so the action
    /// fails as an infrastructure error the client retries instead of an
    /// incomplete result the server would store in the Action Cache.
    ///
    /// The command could have replaced its working directory, or a directory
    /// above it, with a symlink; outputs are read outside the sandbox, so
    /// that fails the upload too.
    async fn upload_outputs(
        &self,
        exec_dir: &Path,
        working_dir: &Path,
        assignment: &WorkAssignment,
    ) -> (
        Vec<OutputFile>,
        Vec<OutputDirectory>,
        Vec<OutputSymlink>,
        Option<String>,
    ) {
        let uploaded = self
            .output_uploader
            .upload_outputs_beneath(
                exec_dir,
                &assignment.working_directory,
                &assignment.output_files,
                &assignment.output_directories,
            )
            .await;
        if let Some(error) = upload_failure(&uploaded.errors) {
            warn!("{} in {}", error, working_dir.display());
            return (vec![], vec![], vec![], Some(error));
        }

        let files = uploaded
            .files
            .into_iter()
            .map(|f| OutputFile {
                path: f.path,
                digest: Some(Digest {
                    hash: f.digest.hash_to_string(),
                    size_bytes: f.digest.size,
                }),
                size_bytes: f.size,
                is_executable: f.is_executable,
            })
            .collect();
        let directories = uploaded
            .directories
            .into_iter()
            .map(|d| OutputDirectory {
                path: d.path,
                tree_digest: Some(Digest {
                    hash: d.tree_digest.hash_to_string(),
                    size_bytes: d.tree_digest.size,
                }),
            })
            .collect();
        let symlinks = uploaded
            .symlinks
            .into_iter()
            .map(|s| OutputSymlink {
                path: s.path,
                target: s.target,
            })
            .collect();
        (files, directories, symlinks, None)
    }

    /// Removes `exec_dir` unless `FERRIS_KEEP_EXECROOT` is set.
    /// The bytes to send inline for one captured stream, or the digest it was
    /// stored in the CAS under when it exceeds the inline threshold, so
    /// neither the result message nor the server holds a large output. A
    /// failed upload sends the threshold's worth inline instead. The file is
    /// removed either way.
    async fn stdio_result(&self, captured: &Captured) -> (Vec<u8>, Option<Digest>) {
        let threshold = inline_output_threshold();
        let result = if captured.size <= threshold as u64 {
            (captured.read().await.unwrap_or_default(), None)
        } else {
            match self.output_uploader.upload_file(&captured.path).await {
                Ok(digest) => (
                    Vec::new(),
                    Some(Digest {
                        hash: digest.hash_to_string(),
                        size_bytes: digest.size,
                    }),
                ),
                Err(e) => {
                    warn!(
                        "Could not store {} in the CAS, sending its first {} bytes inline: {}",
                        captured.path.display(),
                        threshold,
                        e
                    );
                    let mut bytes = captured.read().await.unwrap_or_default();
                    bytes.truncate(threshold);
                    (bytes, None)
                }
            }
        };
        if rbe_core::env::var("FERRIS_KEEP_EXECROOT").is_err() {
            let _ = tokio::fs::remove_file(&captured.path).await;
        }
        result
    }

    async fn cleanup_execroot(&self, exec_dir: &Path) {
        if rbe_core::env::var("FERRIS_KEEP_EXECROOT").is_ok() {
            return;
        }
        if let Err(e) = self.materializer.cleanup_execroot(exec_dir).await {
            warn!("Failed to cleanup execroot: {}", e);
        }
    }
}

/// The working directory of the command, created under `exec_dir` with the
/// parent of every declared output file and every declared output
/// directory, as REAPI requires before the command runs.
///
/// The worker creates these directories outside the sandbox, so a path that
/// is not a relative path of plain names, or that crosses a symlink of the
/// input root, fails the execution instead of leading out of `exec_dir`.
async fn prepare_working_dir(
    exec_dir: &Path,
    assignment: &WorkAssignment,
) -> Result<PathBuf, String> {
    if let Some(path) = unclean_path(assignment) {
        return Err(format!(
            "Invalid path {path:?}: not a relative path of plain names"
        ));
    }
    let working_dir = working_dir(exec_dir, &assignment.working_directory);
    if !assignment.working_directory.is_empty() {
        exec_path::create_dirs_beneath(exec_dir, Path::new(&assignment.working_directory))
            .await
            .map_err(|e| format!("Failed to create the working directory: {e}"))?;
    }
    let file_parents = assignment
        .output_files
        .iter()
        .filter_map(|file| Path::new(file).parent());
    let directories = assignment.output_directories.iter().map(Path::new);
    for relative in file_parents.chain(directories) {
        match exec_path::create_dirs_beneath(&working_dir, relative).await {
            Ok(()) => {}
            Err(e @ ExecPathError::Symlink(_)) => {
                return Err(format!(
                    "Failed to create output directory {}: {e}",
                    relative.display()
                ))
            }
            Err(e) => warn!(
                "Failed to create output directory {:?}: {}",
                working_dir.join(relative),
                e
            ),
        }
    }
    Ok(working_dir)
}

/// The working directory or the first declared output that is not a
/// relative path of plain names.
fn unclean_path(assignment: &WorkAssignment) -> Option<&str> {
    std::iter::once(assignment.working_directory.as_str())
        .filter(|dir| !dir.is_empty())
        .chain(assignment.output_files.iter().map(String::as_str))
        .chain(assignment.output_directories.iter().map(String::as_str))
        .find(|path| !exec_path::is_clean_relative(path))
}

/// The `HOME` and `TMPDIR` of the command, private to its execution
/// directory so that actions never share or leak state through them.
async fn create_sandbox_dirs(exec_dir: &Path) -> (PathBuf, PathBuf) {
    let home_dir = exec_dir.join(".home");
    let tmp_dir = exec_dir.join(".tmp");
    for dir in [&home_dir, &tmp_dir] {
        if let Err(e) = tokio::fs::create_dir_all(dir).await {
            warn!("Failed to create sandbox dir {:?}: {}", dir, e);
        }
    }
    (home_dir, tmp_dir)
}

/// The `os` and `arch` labels of a host, in the vocabulary the server
/// derives from REAPI platforms (`aarch64` is `arm64`, `x86_64` is `amd64`).
fn host_labels(os: &str, arch: &str) -> Vec<String> {
    let arch = match arch {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    };
    vec![format!("os={os}"), format!("arch={arch}")]
}

/// What an action used, as `key=value` fields to aggregate by action
/// digest (`<sha256>-<size>`, as the server sends it): `None` without a
/// cgroup, where the kernel counted nothing.
fn usage_line(usage: &cgroup::Usage, action: Option<&Digest>, wall_ms: i64) -> Option<String> {
    let cpu_usec = usage.cpu_usec?;
    Some(format!(
        "action={} wall_ms={} cpu_ms={} memory_peak_bytes={}",
        action.map_or("", |d| d.hash.as_str()),
        wall_ms,
        cpu_usec / 1000,
        usage.memory_peak.unwrap_or(0)
    ))
}

/// The label that tells whoever lists the workers whether this worker's
/// actions run in cgroups of their own, which under `auto` depends on the node.
fn cgroups_label(enabled: bool) -> String {
    format!("cgroups={}", if enabled { "on" } else { "off" })
}

/// A server message the run loop acts on.
enum ServerEvent {
    /// Queued until a slot is free.
    Assignment(Box<WorkAssignment>),
    /// Cancels the running assignment with this execution id.
    Cancel(String),
}

/// One assignment running on this worker; up to `MAX_CONCURRENT` run at once.
fn result_message(result: ProtoExecutionResult) -> WorkerMessage {
    WorkerMessage {
        payload: Some(worker_message::Payload::Result(result)),
    }
}

/// Resolves when the server cancels the assignment. Dropping the sender
/// (the assignment finished) is not a cancellation.
async fn cancelled(cancel: oneshot::Receiver<()>) {
    if cancel.await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Accounts the blobs a previous container left in the cache, in the
/// background: until it finishes they are linkable but not yet counted
/// against the budget, so eviction only starts late, never wrongly.
fn warm_up_blob_cache(blob_cache: Arc<DiskBackend>) {
    tokio::spawn(async move {
        if let Err(e) = blob_cache.warm_up().await {
            warn!("Blob cache warm-up failed: {}", e);
        }
    });
}

/// Deletes `dir` in the background; it may hold hundreds of thousands of
/// files.
fn remove_legacy_cache(dir: PathBuf) {
    tokio::spawn(async move {
        match tokio::fs::remove_dir_all(&dir).await {
            Ok(()) => info!("Removed the legacy blob cache {}", dir.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(
                "Could not remove the legacy blob cache {}: {}",
                dir.display(),
                e
            ),
        }
    });
}

/// A heartbeat for `worker_id`, `DRAINING` when `draining`.
fn heartbeat_message(worker_id: &str, draining: bool) -> WorkerMessage {
    let state = if draining {
        worker_heartbeat::State::Draining
    } else {
        worker_heartbeat::State::Idle
    };
    WorkerMessage {
        payload: Some(worker_message::Payload::Heartbeat(WorkerHeartbeat {
            worker_id: worker_id.to_string(),
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
            state: state as i32,
            active_executions: vec![],
        })),
    }
}

/// How long a drained worker waits for the server to close the stream after
/// it closed its own half.
const STREAM_CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// Waits until the server ends `inbound`, which it does once it has read
/// everything the worker sent before closing its half: dropping the stream
/// right after the last `send` can lose the last results still buffered.
async fn wait_for_server_close(inbound: &mut tonic::Streaming<ServerMessage>) {
    let closed = async { while let Ok(Some(_)) = inbound.message().await {} };
    if tokio::time::timeout(STREAM_CLOSE_TIMEOUT, closed)
        .await
        .is_err()
    {
        warn!(
            "The server did not close the stream within {:?}",
            STREAM_CLOSE_TIMEOUT
        );
    }
}

/// Resolves at `deadline`; never when there is none.
async fn sleep_until_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// The working directory of the command: `working_directory` under the
/// execution root, or the root itself when empty.
/// The wall clock in Unix milliseconds, the unit of `PhaseTimestamps`.
fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The error of a result whose outputs could not all be uploaded, naming the
/// first few; `None` when every one was.
fn upload_failure(errors: &[(String, String)]) -> Option<String> {
    if errors.is_empty() {
        return None;
    }
    let shown: Vec<String> = errors
        .iter()
        .take(5)
        .map(|(path, error)| format!("{path}: {error}"))
        .collect();
    let more = errors.len().saturating_sub(shown.len());
    Some(format!(
        "Failed to upload {} output(s): {}{}",
        errors.len(),
        shown.join("; "),
        if more > 0 {
            format!("; and {more} more")
        } else {
            String::new()
        }
    ))
}

fn working_dir(exec_dir: &Path, working_directory: &str) -> PathBuf {
    if working_directory.is_empty() {
        exec_dir.to_path_buf()
    } else {
        exec_dir.join(working_directory)
    }
}

/// Whether the action may use the network: its `Network` platform property,
/// else the worker's default.
fn network_allowed(assignment: &WorkAssignment, by_default: bool) -> bool {
    match NetworkAccess::try_from(assignment.network) {
        Ok(NetworkAccess::NetworkOff) => false,
        Ok(NetworkAccess::NetworkOn) => true,
        Ok(NetworkAccess::NetworkWorkerDefault) | Err(_) => by_default,
    }
}

/// The assignment's timeout, or [`DEFAULT_ACTION_TIMEOUT`] when it has none.
fn timeout_of(assignment: &WorkAssignment) -> Duration {
    u64::try_from(assignment.timeout_sec)
        .ok()
        .filter(|&secs| secs > 0)
        .map_or(DEFAULT_ACTION_TIMEOUT, Duration::from_secs)
}

/// The command's environment: `PATH`, `HOME` and `TMPDIR` defaults, each
/// replaced by the action's own value when it sets one, then every other
/// variable of the action, in its order.
fn action_environment(
    assignment: &WorkAssignment,
    home_dir: &Path,
    tmp_dir: &Path,
) -> Vec<(String, String)> {
    let mut env = vec![
        ("PATH".to_string(), DEFAULT_PATH.to_string()),
        ("HOME".to_string(), home_dir.display().to_string()),
        ("TMPDIR".to_string(), tmp_dir.display().to_string()),
    ];
    for var in &assignment.environment_variables {
        env.retain(|(name, _)| name != &var.name);
        env.push((var.name.clone(), var.value.clone()));
    }
    env
}

fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some(cgroup::DELEGATE_ARG) {
        return cgroup::delegate_main().map_err(|e| anyhow::anyhow!("cgroup helper: {e}"));
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run_worker())
}

async fn run_worker() -> anyhow::Result<()> {
    let subscriber = tracing_subscriber::FmtSubscriber::builder()
        .with_env_filter(
            tracing_subscriber::EnvFilter::builder()
                .with_default_directive(tracing_subscriber::filter::LevelFilter::INFO.into())
                .from_env_lossy(),
        )
        .finish();
    tracing::subscriber::set_global_default(subscriber)?;

    let mut config = ResilientWorkerConfig::from_env()?;
    seed_fastrand_from_worker_id(&config.worker_id);
    let action_users = config
        .sandbox
        .as_ref()
        .and_then(|_| ActionUsers::for_this_process());
    if let Some(bwrap) = &config.sandbox {
        let first_user = action_users.as_ref().map(|_| action_user::FIRST_UID);
        check_sandbox(bwrap, Path::new(&config.workdir), first_user).await?;
        match first_user {
            Some(uid) => info!(
                "Actions run under {}, each as a uid of its own from {}",
                bwrap.display(),
                uid
            ),
            None => warn!(
                "Actions run under {} as the worker's uid: one can signal the others and the worker",
                bwrap.display()
            ),
        }
    }
    let cgroups = set_up_cgroups(&config)?.map(Arc::new);
    config.labels.push(cgroups_label(cgroups.is_some()));
    info!(
        "Worker {} for {} (credentials: {})",
        config.worker_id,
        config.server_endpoint,
        if config.auth.is_authenticated() {
            "bearer token"
        } else {
            "none"
        }
    );

    Arc::new(ResilientRbeWorker::new(config, cgroups, action_users).await?)
        .run()
        .await
}

/// The actions' cgroups `config` asks for: `None` when off, or when `auto`
/// and the node does not allow them.
fn set_up_cgroups(config: &ResilientWorkerConfig) -> anyhow::Result<Option<Delegation>> {
    if config.cgroups == cgroup::Mode::Off {
        return Ok(None);
    }
    match Delegation::setup(config.cgroup_reserve_bytes) {
        Ok(delegation) => {
            info!(
                "Actions run in cgroups of their own (shared memory limit: {})",
                delegation
                    .actions_memory_max()
                    .map_or("none".to_string(), |max| format!("{} MiB", max >> 20))
            );
            Ok(Some(delegation))
        }
        Err(e) if config.cgroups == cgroup::Mode::Auto => {
            warn!("Actions run in the worker's cgroup: {}", e);
            Ok(None)
        }
        Err(e) => Err(anyhow::anyhow!("FERRIS_WORKER_CGROUPS=required: {e}")),
    }
}

/// The cgroup an action runs in, from the attempt to `create` it: under
/// `required` an action never runs without one, so a failure fails the action
/// (a process of it could outlive its group and race the output upload).
fn action_cgroup<T>(
    mode: cgroup::Mode,
    execution_id: &str,
    created: Option<std::io::Result<T>>,
) -> Result<Option<T>, String> {
    match created {
        None => Ok(None),
        Some(Ok(cgroup)) => Ok(Some(cgroup)),
        Some(Err(e)) if mode == cgroup::Mode::Required => Err(format!(
            "FERRIS_WORKER_CGROUPS=required: creating the action's cgroup: {e}"
        )),
        Some(Err(e)) => {
            warn!("Assignment {} runs without a cgroup: {}", execution_id, e);
            Ok(None)
        }
    }
}

/// The line added to the stderr of an action the OOM killer ended in.
fn oom_notice(usage: &cgroup::Usage, memory_bytes: u64, cgroups: Option<&Delegation>) -> String {
    let peak = usage.memory_peak.map_or(String::new(), |peak| {
        format!(" after using {} MiB", peak >> 20)
    });
    let shared = cgroups
        .and_then(Delegation::actions_memory_max)
        .map(|max| format!("the running actions share {} MiB", max >> 20));
    let limit = match (memory_bytes, shared) {
        (0, None) => String::new(),
        (0, Some(shared)) => format!(" ({shared})"),
        (own, None) => format!(" (its Memory limit is {} MiB)", own >> 20),
        (own, Some(shared)) => format!(" (its Memory limit is {} MiB; {shared})", own >> 20),
    };
    format!("\nFerrisRBE: the action ran out of memory and the OOM killer ended it{peak}{limit}.\n")
}

/// Appends `notice` to a captured stream, past its capture limit if need be.
async fn append_notice(captured: &mut Captured, notice: &str) {
    use tokio::io::AsyncWriteExt;
    let file = tokio::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&captured.path)
        .await;
    let written = match file {
        Ok(mut file) => file.write_all(notice.as_bytes()).await,
        Err(e) => Err(e),
    };
    match written {
        Ok(()) => {
            captured.size += notice.len() as u64;
            captured.written += notice.len() as u64;
        }
        Err(e) => warn!(
            "Cannot add the OOM notice to {}: {}",
            captured.path.display(),
            e
        ),
    }
}

/// Seeds the thread-local `fastrand` generator from a hash of `worker_id`.
///
/// Reconnection jitter then differs between workers yet is reproducible for
/// each one, so a fleet restarting at the same moment spreads its
/// reconnections instead of hitting the scheduler in lockstep.
fn seed_fastrand_from_worker_id(worker_id: &str) {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    worker_id.hash(&mut hasher);
    let seed = hasher.finish();

    fastrand::seed(seed);
    info!("Seeded fastrand with worker_id={} seed={}", worker_id, seed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::ferris::rbe::worker::EnvironmentVariable;

    fn assignment(env: &[(&str, &str)], timeout_sec: i32) -> WorkAssignment {
        WorkAssignment {
            environment_variables: env
                .iter()
                .map(|(name, value)| EnvironmentVariable {
                    name: name.to_string(),
                    value: value.to_string(),
                })
                .collect(),
            timeout_sec,
            ..Default::default()
        }
    }

    #[test]
    fn the_network_property_overrides_the_worker_default() {
        let with = |network: NetworkAccess| WorkAssignment {
            network: network as i32,
            ..Default::default()
        };
        for by_default in [true, false] {
            assert!(!network_allowed(
                &with(NetworkAccess::NetworkOff),
                by_default
            ));
            assert!(network_allowed(&with(NetworkAccess::NetworkOn), by_default));
            assert_eq!(
                network_allowed(&with(NetworkAccess::NetworkWorkerDefault), by_default),
                by_default
            );
        }
    }

    #[test]
    fn the_action_environment_overrides_the_defaults_and_keeps_its_order() {
        let env = action_environment(
            &assignment(
                &[("LANG", "C.UTF-8"), ("PATH", "/custom/bin"), ("A", "1")],
                0,
            ),
            Path::new("/x/.home"),
            Path::new("/x/.tmp"),
        );
        assert_eq!(
            env,
            vec![
                ("HOME".to_string(), "/x/.home".to_string()),
                ("TMPDIR".to_string(), "/x/.tmp".to_string()),
                ("LANG".to_string(), "C.UTF-8".to_string()),
                ("PATH".to_string(), "/custom/bin".to_string()),
                ("A".to_string(), "1".to_string()),
            ]
        );
    }

    #[test]
    fn without_action_variables_the_defaults_apply() {
        let env = action_environment(&assignment(&[], 0), Path::new("/h"), Path::new("/t"));
        assert_eq!(env[0], ("PATH".to_string(), DEFAULT_PATH.to_string()));
        assert_eq!(env.len(), 3);
    }

    #[test]
    fn default_labels_describe_the_host_in_the_server_vocabulary() {
        assert_eq!(
            host_labels("linux", "aarch64"),
            vec!["os=linux", "arch=arm64"]
        );
        assert_eq!(
            host_labels("linux", "x86_64"),
            vec!["os=linux", "arch=amd64"]
        );
    }

    #[test]
    fn usage_is_logged_only_for_an_action_with_a_cgroup() {
        let action = Digest {
            hash: format!("{}-183", "ab".repeat(32)),
            size_bytes: 0,
        };
        let usage = cgroup::Usage {
            oom_kills: 0,
            memory_peak: Some(3 << 20),
            cpu_usec: Some(1_500_000),
        };
        assert_eq!(
            usage_line(&usage, Some(&action), 2000).as_deref(),
            Some(
                format!(
                    "action={} wall_ms=2000 cpu_ms=1500 memory_peak_bytes=3145728",
                    action.hash
                )
                .as_str()
            )
        );
        assert_eq!(
            usage_line(&cgroup::Usage::default(), Some(&action), 2000),
            None
        );
    }

    #[test]
    fn under_required_an_action_never_runs_without_its_cgroup() {
        let refused = || Some(Err::<(), _>(std::io::Error::other("EBUSY")));
        assert!(action_cgroup(cgroup::Mode::Required, "e", refused())
            .unwrap_err()
            .contains("EBUSY"));
        assert_eq!(action_cgroup(cgroup::Mode::Auto, "e", refused()), Ok(None));
        assert_eq!(
            action_cgroup(cgroup::Mode::Required, "e", Some(Ok(7))),
            Ok(Some(7))
        );
        assert_eq!(action_cgroup::<()>(cgroup::Mode::Off, "e", None), Ok(None));
    }

    #[test]
    fn the_cgroups_label_reports_whether_actions_got_their_own() {
        assert_eq!(cgroups_label(true), "cgroups=on");
        assert_eq!(cgroups_label(false), "cgroups=off");
    }

    #[test]
    fn upload_errors_fail_the_result_naming_the_first_outputs() {
        assert_eq!(upload_failure(&[]), None);
        assert_eq!(
            upload_failure(&[("out/a.jar".into(), "CAS rejected blob".into())]).as_deref(),
            Some("Failed to upload 1 output(s): out/a.jar: CAS rejected blob")
        );
        let many: Vec<(String, String)> = (0..7)
            .map(|i| (format!("out/{i}"), "timeout".to_string()))
            .collect();
        let error = upload_failure(&many).unwrap();
        assert!(error.starts_with("Failed to upload 7 output(s): out/0: timeout;"));
        assert!(error.ends_with("out/4: timeout; and 2 more"));
    }

    #[tokio::test]
    async fn output_parents_never_leave_the_execution_root() {
        let exec_dir = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), exec_dir.path().join("leak")).unwrap();
        let with = |working_directory: &str, files: &[&str], dirs: &[&str]| WorkAssignment {
            working_directory: working_directory.into(),
            output_files: files.iter().map(|f| f.to_string()).collect(),
            output_directories: dirs.iter().map(|d| d.to_string()).collect(),
            ..Default::default()
        };

        let made = prepare_working_dir(
            exec_dir.path(),
            &with("pkg", &["bazel-out/bin/a.o", "top.txt"], &["gen"]),
        )
        .await
        .unwrap();
        assert_eq!(made, exec_dir.path().join("pkg"));
        assert!(made.join("bazel-out/bin").is_dir());
        assert!(made.join("gen").is_dir());

        for (working_directory, files, dirs) in [
            ("/etc", &[][..], &[][..]),
            ("", &["../exec-2/out"][..], &[][..]),
            ("", &[][..], &["/tmp/x"][..]),
            ("leak", &[][..], &[][..]),
            ("", &["leak/made/out"][..], &[][..]),
            ("", &[][..], &["leak/made"][..]),
        ] {
            let refused =
                prepare_working_dir(exec_dir.path(), &with(working_directory, files, dirs)).await;
            assert!(refused.is_err(), "{working_directory:?} {files:?} {dirs:?}");
        }
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn the_working_directory_is_relative_to_the_execution_root() {
        let root = Path::new("/work/exec-1");
        assert_eq!(working_dir(root, ""), root);
        assert_eq!(working_dir(root, "pkg/sub"), root.join("pkg/sub"));
    }

    #[test]
    fn a_missing_or_nonpositive_timeout_uses_the_default() {
        assert_eq!(timeout_of(&assignment(&[], 0)), DEFAULT_ACTION_TIMEOUT);
        assert_eq!(timeout_of(&assignment(&[], -5)), DEFAULT_ACTION_TIMEOUT);
        assert_eq!(timeout_of(&assignment(&[], 42)), Duration::from_secs(42));
    }

    #[tokio::test]
    async fn dropping_the_cancel_sender_is_not_a_cancellation() {
        let (cancel_tx, cancel_rx) = oneshot::channel();
        drop(cancel_tx);
        let fired = tokio::time::timeout(Duration::from_millis(100), cancelled(cancel_rx)).await;
        assert!(fired.is_err(), "a dropped sender must not cancel");

        let (cancel_tx, cancel_rx) = oneshot::channel();
        cancel_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), cancelled(cancel_rx))
            .await
            .expect("an explicit cancel resolves");
    }
}
