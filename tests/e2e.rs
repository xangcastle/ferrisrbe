//! End-to-end remote execution: the real `server` and `worker` binaries,
//! driven over REAPI the way Bazel drives them.
//!
//! Every test starts its own server and worker on free local ports, uploads
//! an `Action`, its `Command` and input root to the CAS, calls `Execute`, and
//! checks the `ExecuteResponse` and, through the CAS and the Action Cache,
//! what the worker produced. The BES retention runs against a server alone,
//! on builds a previous process left on disk.

use futures::{FutureExt, StreamExt};
use prost::Message;
use rbe_core::grpc_credentials::BearerAuth;
use rbe_proto::build::bazel::remote::execution::v2::{
    action_cache_client::ActionCacheClient, batch_update_blobs_request,
    content_addressable_storage_client::ContentAddressableStorageClient,
    execution_client::ExecutionClient, platform, Action, ActionResult, BatchReadBlobsRequest,
    BatchUpdateBlobsRequest, Command, Digest, Directory, DirectoryNode, ExecuteRequest,
    ExecuteResponse, FileNode, GetActionResultRequest, Platform, SymlinkNode, WaitExecutionRequest,
};
use rbe_proto::ferris::rbe::worker::worker_service_client::WorkerServiceClient;
use rbe_proto::google::bytestream::{
    byte_stream_client::ByteStreamClient, ReadRequest, WriteRequest,
};
use rbe_proto::google::longrunning::Operation;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::process::{Child, Command as Process};
use tonic::transport::{Certificate, Channel, ClientTlsConfig};
use tonic::Code;

/// How long a test waits for an operation before giving up.
const OPERATION_DEADLINE: Duration = Duration::from_secs(60);

/// Turns a cluster's client token into its worker token.
const WORKER_TOKEN_SUFFIX: &str = "-worker";

/// A server and a worker connected to it, killed when dropped.
struct Cluster {
    dir: tempfile::TempDir,
    _server: Child,
    worker: Child,
    channel: Channel,
    endpoint: String,
    /// What the test client presents; the worker presents it with
    /// [`WORKER_TOKEN_SUFFIX`] appended.
    auth: BearerAuth,
}

/// A port no other cluster of this test process was given. The OS can hand
/// a just-released port out again, and two clusters sharing one would bind
/// the same address, or connect a test to another test's server.
fn free_port() -> u16 {
    static GIVEN: Mutex<BTreeSet<u16>> = Mutex::new(BTreeSet::new());
    loop {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        if GIVEN.lock().unwrap().insert(port) {
            return port;
        }
    }
}

fn binary(env: &str) -> PathBuf {
    PathBuf::from(std::env::var(env).unwrap_or_else(|_| panic!("{env} is not set")))
}

/// Under `bazel coverage`, the child's profile pattern with LLVM's continuous
/// mode (`%c`): the counters live in a mapped file, so a server or worker that
/// a test ends with SIGKILL (`kill_on_drop`, `restart_server`) still leaves its
/// profile instead of losing it at a missed exit.
fn continuous_profile() -> Option<String> {
    let pattern = std::env::var("LLVM_PROFILE_FILE").ok()?;
    Some(if pattern.contains("%c") {
        pattern
    } else {
        format!("%c{pattern}")
    })
}

fn log_file(dir: &tempfile::TempDir, name: &str) -> Stdio {
    std::fs::File::create(dir.path().join(name)).unwrap().into()
}

/// Server starts attempted before a test gives up; a start fails when
/// another process takes one of its ports between choosing and binding it.
const SERVER_START_ATTEMPTS: usize = 5;

/// How long a server that accepts connections must stay alive before it is
/// trusted to own its ports.
const SERVER_SETTLE: Duration = Duration::from_millis(300);

/// Starts a server on fresh ports, and returns it with its endpoint and a
/// connected channel once both of its ports accept connections and it is
/// still running [`SERVER_SETTLE`] later. A server that exits meanwhile (its
/// port was taken, typically) is an `Err` with its stderr, so the caller can
/// retry on other ports; checking liveness also rules out having connected to
/// another process listening on the same port.
/// A self-signed certificate for `localhost` the server serves and the
/// clients trust as their CA.
struct TestTls {
    cert: String,
    key: String,
}

impl TestTls {
    fn localhost() -> Self {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        Self {
            cert: certified.cert.pem(),
            key: certified.key_pair.serialize_pem(),
        }
    }
}

async fn start_server(
    dir: &tempfile::TempDir,
    token: Option<&str>,
    tls: Option<&TestTls>,
    env: &[(&str, &str)],
) -> Result<(Child, String, Channel, u16), String> {
    start_server_on(dir, free_port(), token, tls, env).await
}

/// [`start_server`] with its gRPC listener on `grpc_port`, as a server that
/// replaces another at the same address.
async fn start_server_on(
    dir: &tempfile::TempDir,
    grpc_port: u16,
    token: Option<&str>,
    tls: Option<&TestTls>,
    env: &[(&str, &str)],
) -> Result<(Child, String, Channel, u16), String> {
    let http_port = free_port();
    let endpoint = match tls {
        Some(_) => format!("https://localhost:{grpc_port}"),
        None => format!("http://127.0.0.1:{grpc_port}"),
    };

    let mut server = Process::new(binary("RBE_SERVER_BIN"));
    if let Some(profile) = continuous_profile() {
        server.env("LLVM_PROFILE_FILE", profile);
    }
    if let Some(token) = token {
        server
            .env("FERRIS_GRPC_AUTH_ENABLED", "true")
            .env("FERRIS_AUTH_STATIC_TOKENS", token)
            .env(
                "FERRIS_AUTH_WORKER_TOKENS",
                format!("{token}{WORKER_TOKEN_SUFFIX}"),
            );
    }
    if let Some(tls) = tls {
        server
            .env("FERRIS_TLS_CERT", &tls.cert)
            .env("FERRIS_TLS_KEY", &tls.key);
    }
    let mut server = server
        .envs(env.iter().copied())
        .env("FERRIS_BIND_ADDRESS", "127.0.0.1")
        .env("FERRIS_PORT", grpc_port.to_string())
        .env("FERRIS_HTTP_PORT", http_port.to_string())
        .env("FERRIS_CACHE_DIR", dir.path().join("cache"))
        .env("FERRIS_BES_DATA_DIR", dir.path().join("bes"))
        .env("RUST_LOG", "info")
        .stdout(log_file(dir, "server.log"))
        .stderr(log_file(dir, "server.err"))
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let exited = |server: &mut Child| -> Option<String> {
        server.try_wait().unwrap().map(|status| {
            let stderr = std::fs::read_to_string(dir.path().join("server.err")).unwrap_or_default();
            format!("server on {endpoint} exited with {status}:\n{stderr}")
        })
    };

    let deadline = Instant::now() + Duration::from_secs(30);
    let channel = loop {
        if let Some(failure) = exited(&mut server) {
            return Err(failure);
        }
        let http_up = tokio::net::TcpStream::connect(("127.0.0.1", http_port))
            .await
            .is_ok();
        let mut grpc = Channel::from_shared(endpoint.clone()).unwrap();
        if let Some(tls) = tls {
            grpc = grpc
                .tls_config(ClientTlsConfig::new().ca_certificate(Certificate::from_pem(&tls.cert)))
                .unwrap();
        }
        let grpc = grpc.connect().await;
        match grpc {
            Ok(channel) if http_up => break channel,
            _ if Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(50)).await,
            _ => return Err(format!("server never listened on {endpoint}")),
        }
    };

    tokio::time::sleep(SERVER_SETTLE).await;
    match exited(&mut server) {
        Some(failure) => Err(failure),
        None => Ok((server, endpoint, channel, http_port)),
    }
}

impl Cluster {
    async fn start() -> Self {
        Self::start_configured(None, None, None, None).await
    }

    /// A cluster whose server requires `token` on every gRPC call, as
    /// production does, when one is given.
    async fn start_with_token(token: Option<&str>) -> Self {
        Self::start_configured(token, None, None, None).await
    }

    /// A cluster whose worker runs up to `max_concurrent` actions at once.
    async fn start_with_capacity(max_concurrent: usize) -> Self {
        Self::start_configured(None, Some(max_concurrent), None, None).await
    }

    /// A cluster whose worker advertises exactly `labels` (`WORKER_LABELS`).
    async fn start_with_labels(labels: &str) -> Self {
        Self::start_configured(None, None, Some(labels), None).await
    }

    /// A cluster whose server serves TLS with a self-signed certificate the
    /// worker trusts through `FERRIS_TLS_CA_CERT`.
    async fn start_with_tls() -> Self {
        Self::start_configured(None, None, None, Some(&TestTls::localhost())).await
    }

    async fn start_configured(
        token: Option<&str>,
        max_concurrent: Option<usize>,
        labels: Option<&str>,
        tls: Option<&TestTls>,
    ) -> Self {
        let dir = tempfile::TempDir::new().unwrap();
        let mut failures = Vec::new();
        let (server, endpoint, channel, _) = loop {
            match start_server(&dir, token, tls, &[]).await {
                Ok(started) => break started,
                Err(failure) if failures.len() + 1 < SERVER_START_ATTEMPTS => {
                    failures.push(failure)
                }
                Err(failure) => {
                    failures.push(failure);
                    panic!("the server did not start:\n{}", failures.join("\n---\n"));
                }
            }
        };

        let mut worker = Process::new(binary("RBE_WORKER_BIN"));
        if let Some(profile) = continuous_profile() {
            worker.env("LLVM_PROFILE_FILE", profile);
        }
        if let Some(token) = token {
            worker.env(
                "FERRIS_WORKER_TOKEN",
                format!("{token}{WORKER_TOKEN_SUFFIX}"),
            );
        }
        if let Some(max_concurrent) = max_concurrent {
            worker.env("FERRIS_MAX_CONCURRENT", max_concurrent.to_string());
        }
        if let Some(labels) = labels {
            worker.env("FERRIS_WORKER_LABELS", labels);
        }
        if let Some(tls) = tls {
            worker.env("FERRIS_TLS_CA_CERT", &tls.cert);
        }
        let worker_process = worker
            .env("FERRIS_SERVER_ENDPOINT", &endpoint)
            .env("FERRIS_CAS_ENDPOINT", &endpoint)
            .env("FERRIS_WORKDIR", dir.path().join("work"))
            .env("FERRIS_WORKER_ID", "e2e-worker")
            .env("RUST_LOG", "info")
            .stdout(log_file(&dir, "worker.log"))
            .stderr(log_file(&dir, "worker.err"))
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        Self {
            dir,
            _server: server,
            worker: worker_process,
            channel,
            endpoint,
            auth: BearerAuth::new(token).unwrap(),
        }
    }

    /// Waits until the worker's log contains `needle`, so a test acts on a
    /// state the worker reached rather than on a guess of how long it takes.
    async fn wait_for_worker_log(&self, needle: &str) {
        let deadline = Instant::now() + OPERATION_DEADLINE;
        while Instant::now() < deadline {
            let log =
                std::fs::read_to_string(self.dir.path().join("worker.log")).unwrap_or_default();
            if log.contains(needle) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the worker never logged {needle:?}\n{}", self.logs());
    }

    /// Kills the server and starts another on the same address and cache
    /// directory, as a rollout of the server does under its workers.
    async fn restart_server(&mut self) {
        self._server.kill().await.unwrap();
        let port = self.endpoint.rsplit(':').next().unwrap().parse().unwrap();
        let mut failures = Vec::new();
        let (server, _, channel, _) = loop {
            match start_server_on(&self.dir, port, None, None, &[]).await {
                Ok(started) => break started,
                Err(failure) if failures.len() + 1 < SERVER_START_ATTEMPTS => {
                    failures.push(failure);
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(failure) => {
                    failures.push(failure);
                    panic!("the server did not restart:\n{}", failures.join("\n---\n"));
                }
            }
        };
        self._server = server;
        self.channel = channel;
    }

    /// Sends SIGTERM to the worker, as Kubernetes does to drain a pod.
    fn terminate_worker(&self) {
        let pid = self.worker.id().expect("the worker is running");
        let killed = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        assert_eq!(killed, 0, "{}", std::io::Error::last_os_error());
    }

    /// The server and worker logs, to explain a failed assertion.
    fn logs(&self) -> String {
        ["server.log", "server.err", "worker.log", "worker.err"]
            .iter()
            .map(|name| {
                let text = std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default();
                format!("===== {name}\n{text}")
            })
            .collect()
    }

    async fn upload(&self, blobs: Vec<Vec<u8>>) {
        let requests = blobs
            .into_iter()
            .map(|data| batch_update_blobs_request::Request {
                digest: Some(digest_of(&data)),
                data,
                compressor: 0,
            })
            .collect();
        let response = ContentAddressableStorageClient::with_interceptor(
            self.channel.clone(),
            self.auth.clone(),
        )
        .batch_update_blobs(BatchUpdateBlobsRequest {
            requests,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
        for r in response.responses {
            assert_eq!(r.status.map_or(0, |s| s.code), 0, "upload failed");
        }
    }

    /// One `ByteStream.Write` of `data` in a single request with
    /// `finish_write`, at `write_offset`, whose request stream then stays
    /// open, like a client that waits for the response before half-closing.
    async fn write_in_one_request(
        &self,
        data: &[u8],
        write_offset: i64,
    ) -> Result<i64, tonic::Status> {
        let digest = digest_of(data);
        let request = WriteRequest {
            resource_name: format!("uploads/e2e/blobs/{}/{}", digest.hash, digest.size_bytes),
            write_offset,
            finish_write: true,
            data: data.to_vec(),
        };
        let requests = futures::stream::iter([request]).chain(futures::stream::pending());
        let mut client =
            ByteStreamClient::with_interceptor(self.channel.clone(), self.auth.clone());
        tokio::time::timeout(Duration::from_secs(10), client.write(requests))
            .await
            .unwrap_or_else(|_| panic!("Write never answered\n{}", self.logs()))
            .map(|response| response.into_inner().committed_size)
    }

    /// One `ByteStream.Write` of `data` in `chunk`-byte requests, the last one
    /// with `finish_write`, as Bazel uploads a blob larger than one chunk.
    async fn write_in_chunks(&self, data: &[u8], chunk: usize) -> Result<i64, tonic::Status> {
        let digest = digest_of(data);
        let resource_name = format!("uploads/e2e/blobs/{}/{}", digest.hash, digest.size_bytes);
        let chunks: Vec<&[u8]> = data.chunks(chunk).collect();
        let last = chunks.len() - 1;
        let requests: Vec<WriteRequest> = chunks
            .into_iter()
            .enumerate()
            .map(|(i, part)| WriteRequest {
                resource_name: if i == 0 {
                    resource_name.clone()
                } else {
                    String::new()
                },
                write_offset: (i * chunk) as i64,
                finish_write: i == last,
                data: part.to_vec(),
            })
            .collect();
        let mut client =
            ByteStreamClient::with_interceptor(self.channel.clone(), self.auth.clone());
        tokio::time::timeout(
            Duration::from_secs(10),
            client.write(futures::stream::iter(requests)),
        )
        .await
        .unwrap_or_else(|_| panic!("Write never answered\n{}", self.logs()))
        .map(|response| response.into_inner().committed_size)
    }

    async fn read(&self, digest: &Digest) -> Vec<u8> {
        let response = ContentAddressableStorageClient::with_interceptor(
            self.channel.clone(),
            self.auth.clone(),
        )
        .batch_read_blobs(BatchReadBlobsRequest {
            digests: vec![digest.clone()],
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
        response.responses.into_iter().next().unwrap().data
    }

    /// Uploads `action`'s blobs and runs it to completion.
    async fn execute(&self, action: &TestAction) -> Result<ExecuteResponse, tonic::Status> {
        let stream = self.submit(action).await?;
        self.outcome(stream).await
    }

    /// Uploads `action`'s blobs and calls `Execute`, returning its stream.
    async fn submit(
        &self,
        action: &TestAction,
    ) -> Result<tonic::Streaming<Operation>, tonic::Status> {
        self.upload(action.blobs()).await;
        Ok(
            ExecutionClient::with_interceptor(self.channel.clone(), self.auth.clone())
                .execute(ExecuteRequest {
                    action_digest: Some(action.digest()),
                    ..Default::default()
                })
                .await?
                .into_inner(),
        )
    }

    /// Attaches to the operation `name` with `WaitExecution` and waits for it.
    async fn wait(&self, name: String) -> Result<ExecuteResponse, tonic::Status> {
        let stream = ExecutionClient::with_interceptor(self.channel.clone(), self.auth.clone())
            .wait_execution(WaitExecutionRequest { name })
            .await?
            .into_inner();
        self.outcome(stream).await
    }

    /// Reads an operation stream until the operation is done, and returns its
    /// `ExecuteResponse` or error.
    async fn outcome(
        &self,
        mut stream: tonic::Streaming<Operation>,
    ) -> Result<ExecuteResponse, tonic::Status> {
        let wait = async {
            while let Some(operation) = stream.message().await? {
                if operation.done {
                    use rbe_proto::google::longrunning::operation::Result as OpResult;
                    return match operation.result {
                        Some(OpResult::Response(any)) => {
                            Ok(ExecuteResponse::decode(any.value.as_slice()).unwrap())
                        }
                        Some(OpResult::Error(status)) => Err(tonic::Status::new(
                            Code::from_i32(status.code),
                            status.message,
                        )),
                        None => panic!("done operation without a result"),
                    };
                }
            }
            panic!("the operation stream ended before the operation was done")
        };
        match tokio::time::timeout(OPERATION_DEADLINE, wait).await {
            Ok(result) => result,
            Err(_) => panic!("operation did not finish in time\n{}", self.logs()),
        }
    }

    async fn cached_result(&self, action: &TestAction) -> Result<ActionResult, tonic::Status> {
        ActionCacheClient::with_interceptor(self.channel.clone(), self.auth.clone())
            .get_action_result(GetActionResultRequest {
                action_digest: Some(action.digest()),
                ..Default::default()
            })
            .await
            .map(tonic::Response::into_inner)
    }

    /// The stdout of a result, inline or from the CAS.
    async fn stdout(&self, result: &ActionResult) -> Vec<u8> {
        match &result.stdout_digest {
            Some(digest) if result.stdout_raw.is_empty() && digest.size_bytes > 0 => {
                self.read(digest).await
            }
            _ => result.stdout_raw.clone(),
        }
    }
}

fn digest_of(data: &[u8]) -> Digest {
    Digest {
        hash: hex::encode(Sha256::digest(data)),
        size_bytes: data.len() as i64,
    }
}

/// An action together with the blobs it references.
struct TestAction {
    command: Command,
    input_root: Vec<u8>,
    extra_blobs: Vec<Vec<u8>>,
    timeout: Option<Duration>,
    platform: Option<Platform>,
}

impl TestAction {
    fn bash(script: &str, output_paths: &[&str]) -> Self {
        Self {
            command: Command {
                arguments: vec!["/bin/bash".into(), "-c".into(), script.into()],
                output_paths: output_paths.iter().map(|p| p.to_string()).collect(),
                ..Default::default()
            },
            input_root: Directory::default().encode_to_vec(),
            extra_blobs: vec![],
            timeout: None,
            platform: None,
        }
    }

    fn action(&self) -> Action {
        Action {
            command_digest: Some(digest_of(&self.command.encode_to_vec())),
            input_root_digest: Some(digest_of(&self.input_root)),
            timeout: self.timeout.map(|t| prost_types::Duration {
                seconds: t.as_secs() as i64,
                nanos: 0,
            }),
            platform: self.platform.clone(),
            ..Default::default()
        }
    }

    fn digest(&self) -> Digest {
        digest_of(&self.action().encode_to_vec())
    }

    fn blobs(&self) -> Vec<Vec<u8>> {
        let mut blobs = vec![
            self.action().encode_to_vec(),
            self.command.encode_to_vec(),
            self.input_root.clone(),
        ];
        blobs.extend(self.extra_blobs.iter().cloned());
        blobs
    }
}

fn platform_of(pairs: &[(&str, &str)]) -> Platform {
    Platform {
        properties: pairs
            .iter()
            .map(|(name, value)| platform::Property {
                name: name.to_string(),
                value: value.to_string(),
            })
            .collect(),
    }
}

/// The REAPI platform of the machine the test runs on.
fn host_platform() -> Platform {
    let isa = match std::env::consts::ARCH {
        "aarch64" => "arm-a64",
        "x86_64" => "x86-64",
        other => panic!("no REAPI ISA for {other}"),
    };
    platform_of(&[("OSFamily", std::env::consts::OS), ("ISA", isa)])
}

#[tokio::test]
async fn a_terminated_worker_finishes_its_running_action_then_exits() {
    let mut cluster = Cluster::start().await;
    let action = TestAction::bash("sleep 2; echo drained > out.txt", &["out.txt"]);

    let execution = cluster.execute(&action);
    let terminate = async {
        cluster.wait_for_worker_log("Executing assignment").await;
        cluster.terminate_worker();
    };
    let (response, ()) = tokio::join!(execution, terminate);

    let result = response.unwrap().result.unwrap();
    assert_eq!(result.exit_code, 0, "{}", cluster.logs());
    assert_eq!(result.output_files.len(), 1, "{}", cluster.logs());
    let exit = tokio::time::timeout(Duration::from_secs(10), cluster.worker.wait())
        .await
        .unwrap_or_else(|_| panic!("the worker did not exit after draining\n{}", cluster.logs()))
        .unwrap();
    assert!(exit.success(), "{exit}\n{}", cluster.logs());
}

#[tokio::test]
async fn a_draining_worker_reports_its_action_through_a_restarted_server() {
    let mut cluster = Cluster::start().await;
    let action = TestAction::bash("sleep 4; echo survived > out.txt", &["out.txt"]);

    let _execution = cluster.submit(&action).await.unwrap();
    cluster.wait_for_worker_log("Executing assignment").await;
    cluster.terminate_worker();
    cluster.wait_for_worker_log("SIGTERM: draining 1").await;
    cluster.restart_server().await;
    cluster
        .wait_for_worker_log("reconnecting to report them")
        .await;

    let exit = tokio::time::timeout(OPERATION_DEADLINE, cluster.worker.wait())
        .await
        .unwrap_or_else(|_| panic!("the worker did not exit after draining\n{}", cluster.logs()))
        .unwrap();
    assert!(exit.success(), "{exit}\n{}", cluster.logs());
    let cached = cluster
        .cached_result(&action)
        .await
        .unwrap_or_else(|e| panic!("the action was not cached: {e}\n{}", cluster.logs()));
    assert_eq!(cached.exit_code, 0, "{}", cluster.logs());
    assert_eq!(cached.output_files.len(), 1, "{}", cluster.logs());
}

#[tokio::test]
async fn a_successful_action_returns_its_outputs_and_is_cached() {
    let cluster = Cluster::start().await;
    let action = TestAction::bash("echo hi > out.txt; echo on-stdout", &["out.txt"]);

    let response = cluster.execute(&action).await.unwrap();
    assert_eq!(response.status.unwrap().code, 0, "{}", cluster.logs());
    let result = response.result.unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(cluster.stdout(&result).await, b"on-stdout\n");
    let metadata = result
        .execution_metadata
        .clone()
        .expect("execution metadata");
    assert!(!metadata.worker.is_empty());
    let seconds = |t: &Option<prost_types::Timestamp>| t.as_ref().expect("timestamp").seconds;
    assert!(seconds(&metadata.queued_timestamp) <= seconds(&metadata.worker_start_timestamp));
    assert!(
        seconds(&metadata.execution_start_timestamp)
            <= seconds(&metadata.execution_completed_timestamp)
    );
    assert!(
        seconds(&metadata.output_upload_completed_timestamp)
            <= seconds(&metadata.worker_completed_timestamp)
    );
    assert_eq!(result.output_files.len(), 1, "{}", cluster.logs());
    let out = &result.output_files[0];
    assert_eq!(out.path, "out.txt");
    assert_eq!(out.digest.as_ref().unwrap(), &digest_of(b"hi\n"));
    assert_eq!(cluster.read(out.digest.as_ref().unwrap()).await, b"hi\n");

    let cached = cluster.cached_result(&action).await.unwrap();
    assert_eq!(cached.output_files[0].path, "out.txt");
    let again = cluster.execute(&action).await.unwrap();
    assert!(
        again.cached_result,
        "the second Execute is served from the Action Cache"
    );
}

#[tokio::test]
async fn a_failing_action_is_an_ok_status_that_keeps_its_outputs_and_is_not_cached() {
    let cluster = Cluster::start().await;
    let action = TestAction::bash("echo partial > out.txt; exit 3", &["out.txt"]);

    let response = cluster.execute(&action).await.unwrap();
    assert_eq!(response.status.unwrap().code, 0, "{}", cluster.logs());
    let result = response.result.unwrap();
    assert_eq!(result.exit_code, 3);
    assert_eq!(
        result.output_files.len(),
        1,
        "a failed test still reports its logs"
    );
    assert_eq!(
        cluster.cached_result(&action).await.unwrap_err().code(),
        Code::NotFound
    );
}

#[tokio::test]
async fn an_action_past_its_timeout_is_killed_and_deadline_exceeded() {
    let cluster = Cluster::start().await;
    let mut action = TestAction::bash("sleep 60", &[]);
    action.timeout = Some(Duration::from_secs(1));

    let started = Instant::now();
    let response = cluster.execute(&action).await.unwrap();
    assert_eq!(response.status.unwrap().code, Code::DeadlineExceeded as i32);
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn the_command_runs_in_its_working_directory_with_its_environment() {
    let cluster = Cluster::start().await;
    let pkg = Directory::default().encode_to_vec();
    let root = Directory {
        directories: vec![DirectoryNode {
            name: "pkg".into(),
            digest: Some(digest_of(&pkg)),
        }],
        ..Default::default()
    };
    let mut action = TestAction::bash(
        r#"echo "$GREETING $(basename "$PWD")" > out.txt"#,
        &["out.txt"],
    );
    action.command.working_directory = "pkg".into();
    action.command.environment_variables.push(
        rbe_proto::build::bazel::remote::execution::v2::command::EnvironmentVariable {
            name: "GREETING".into(),
            value: "hello".into(),
        },
    );
    action.input_root = root.encode_to_vec();
    action.extra_blobs.push(pkg);

    let response = cluster.execute(&action).await.unwrap();
    assert_eq!(response.status.unwrap().code, 0, "{}", cluster.logs());
    let result = response.result.unwrap();
    assert_eq!(result.exit_code, 0, "{}", cluster.logs());
    let out = &result.output_files[0];
    assert_eq!(
        out.path, "out.txt",
        "outputs are relative to the working directory"
    );
    assert_eq!(
        cluster.read(out.digest.as_ref().unwrap()).await,
        b"hello pkg\n"
    );
}

#[tokio::test]
async fn input_symlinks_are_materialized_and_output_symlinks_come_back_as_symlinks() {
    let cluster = Cluster::start().await;
    let content = b"through the link\n".to_vec();
    let data = Directory {
        files: vec![FileNode {
            name: "file.txt".into(),
            digest: Some(digest_of(&content)),
            ..Default::default()
        }],
        ..Default::default()
    }
    .encode_to_vec();
    let root = Directory {
        directories: vec![DirectoryNode {
            name: "data".into(),
            digest: Some(digest_of(&data)),
        }],
        symlinks: vec![SymlinkNode {
            name: "link".into(),
            target: "data/file.txt".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut action = TestAction::bash(
        "cat link > out.txt && ln -s ../not/here dangling",
        &["out.txt", "dangling"],
    );
    action.input_root = root.encode_to_vec();
    action.extra_blobs.push(data);
    action.extra_blobs.push(content.clone());

    let result = cluster.execute(&action).await.unwrap().result.unwrap();
    assert_eq!(result.exit_code, 0, "{}", cluster.logs());
    let out = &result.output_files[0];
    assert_eq!(cluster.read(out.digest.as_ref().unwrap()).await, content);
    assert_eq!(result.output_symlinks.len(), 1, "{}", cluster.logs());
    assert_eq!(result.output_symlinks[0].path, "dangling");
    assert_eq!(result.output_symlinks[0].target, "../not/here");
}

#[tokio::test]
async fn an_output_path_that_is_a_directory_is_returned_as_one() {
    let cluster = Cluster::start().await;
    let action = TestAction::bash("mkdir -p tree/sub && echo leaf > tree/sub/leaf", &["tree"]);

    let result = cluster.execute(&action).await.unwrap().result.unwrap();
    assert_eq!(result.exit_code, 0, "{}", cluster.logs());
    assert!(result.output_files.is_empty());
    assert_eq!(result.output_directories.len(), 1, "{}", cluster.logs());
    assert_eq!(result.output_directories[0].path, "tree");
}

#[tokio::test]
async fn an_action_for_the_host_platform_runs_and_an_unknown_one_is_refused() {
    let cluster = Cluster::start().await;

    let mut host = TestAction::bash("true", &[]);
    host.platform = Some(host_platform());
    let response = cluster.execute(&host).await.unwrap();
    assert_eq!(response.status.unwrap().code, 0, "{}", cluster.logs());

    let mut unknown = TestAction::bash("true", &[]);
    unknown.platform = Some(platform_of(&[("container-image", "docker://nope")]));
    assert_eq!(
        cluster.execute(&unknown).await.unwrap_err().code(),
        Code::InvalidArgument
    );
}

#[tokio::test]
async fn with_grpc_authentication_the_worker_and_the_client_present_a_token() {
    let cluster = Cluster::start_with_token(Some("e2e-token")).await;
    let action = TestAction::bash("echo authenticated > out.txt", &["out.txt"]);

    let response = cluster.execute(&action).await.unwrap();
    assert_eq!(response.status.unwrap().code, 0, "{}", cluster.logs());
    let result = response.result.unwrap();
    assert_eq!(result.exit_code, 0, "{}", cluster.logs());
    assert_eq!(
        cluster
            .read(result.output_files[0].digest.as_ref().unwrap())
            .await,
        b"authenticated\n"
    );

    let anonymous = ExecutionClient::new(cluster.channel.clone())
        .execute(ExecuteRequest {
            action_digest: Some(action.digest()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(anonymous.code(), Code::Unauthenticated);

    let client_as_worker =
        WorkerServiceClient::with_interceptor(cluster.channel.clone(), cluster.auth.clone())
            .stream_work(futures::stream::empty())
            .await
            .unwrap_err();
    assert_eq!(client_as_worker.code(), Code::PermissionDenied);
}

#[tokio::test]
async fn over_tls_the_worker_verifies_the_server_and_runs_actions() {
    let cluster = Cluster::start_with_tls().await;
    let action = TestAction::bash("echo encrypted > out.txt", &["out.txt"]);

    let response = cluster.execute(&action).await.unwrap();
    let result = response.result.unwrap();
    assert_eq!(result.exit_code, 0, "{}", cluster.logs());
    assert_eq!(
        cluster
            .read(result.output_files[0].digest.as_ref().unwrap())
            .await,
        b"encrypted\n"
    );
}

/// An action that marks itself running in `rendezvous` and succeeds only if
/// it sees `other`'s mark while it is still running, within 10 seconds.
fn meets(rendezvous: &std::path::Path, me: &str, other: &str) -> TestAction {
    let script = format!(
        "touch \"$RENDEZVOUS/{me}\"; for _ in $(seq 100); do \
         [ -e \"$RENDEZVOUS/{other}\" ] && exit 0; sleep 0.1; done; exit 1"
    );
    let mut action = TestAction::bash(&script, &[]);
    action.command.environment_variables.push(
        rbe_proto::build::bazel::remote::execution::v2::command::EnvironmentVariable {
            name: "RENDEZVOUS".into(),
            value: rendezvous.display().to_string(),
        },
    );
    action
}

#[tokio::test]
async fn a_critical_action_for_a_pool_runs_on_the_worker_of_that_pool() {
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    };
    let cluster = Cluster::start_with_labels(&format!(
        "os={},arch={arch},pool=fast",
        std::env::consts::OS
    ))
    .await;
    let mut action = TestAction::bash("echo fast > out.txt", &["out.txt"]);
    action.platform = Some(platform_of(&[("Pool", "fast"), ("Priority", "critical")]));

    let result = cluster.execute(&action).await.unwrap().result.unwrap();
    assert_eq!(result.exit_code, 0, "{}", cluster.logs());
}

#[tokio::test]
async fn a_burst_of_more_assignments_than_ten_all_run() {
    let cluster = Cluster::start_with_capacity(32).await;
    let actions: Vec<TestAction> = (0..32)
        .map(|i| TestAction::bash(&format!("echo {i} > out.txt"), &["out.txt"]))
        .collect();

    let responses = tokio::time::timeout(
        Duration::from_secs(60),
        futures::future::join_all(actions.iter().map(|action| cluster.execute(action))),
    )
    .await
    .unwrap_or_else(|_| panic!("the burst never finished\n{}", cluster.logs()));

    for response in responses {
        assert_eq!(
            response.unwrap().result.unwrap().exit_code,
            0,
            "{}",
            cluster.logs()
        );
    }
}

#[tokio::test]
async fn a_worker_runs_several_actions_at_once() {
    let cluster = Cluster::start().await;
    let rendezvous = tempfile::TempDir::new().unwrap();
    let first = meets(rendezvous.path(), "first", "second");
    let second = meets(rendezvous.path(), "second", "first");

    let (first, second) = tokio::join!(cluster.execute(&first), cluster.execute(&second));

    for response in [first.unwrap(), second.unwrap()] {
        assert_eq!(
            response.result.unwrap().exit_code,
            0,
            "each action must see the other running: they did not overlap\n{}",
            cluster.logs()
        );
    }
}

#[tokio::test]
async fn a_write_in_one_request_is_answered_before_the_client_half_closes() {
    let cluster = Cluster::start().await;
    let data = b"one chunk".to_vec();

    assert_eq!(
        cluster.write_in_one_request(&data, 0).await.unwrap(),
        data.len() as i64
    );
    assert_eq!(cluster.read(&digest_of(&data)).await, data);
}

/// `data` written with `ByteStream.Write` as zstd in `chunk`-byte requests,
/// each `write_offset` the compressed bytes sent before it, as REAPI asks.
async fn write_zstd(
    cluster: &Cluster,
    data: &[u8],
    packed: &[u8],
    chunk: usize,
) -> Result<i64, tonic::Status> {
    let digest = digest_of(data);
    let resource_name = format!(
        "uploads/e2e/compressed-blobs/zstd/{}/{}",
        digest.hash, digest.size_bytes
    );
    let chunks: Vec<&[u8]> = packed.chunks(chunk).collect();
    let last = chunks.len() - 1;
    let requests: Vec<WriteRequest> = chunks
        .into_iter()
        .enumerate()
        .map(|(i, part)| WriteRequest {
            resource_name: if i == 0 {
                resource_name.clone()
            } else {
                String::new()
            },
            write_offset: (i * chunk) as i64,
            finish_write: i == last,
            data: part.to_vec(),
        })
        .collect();
    ByteStreamClient::with_interceptor(cluster.channel.clone(), cluster.auth.clone())
        .write(futures::stream::iter(requests))
        .await
        .map(|response| response.into_inner().committed_size)
}

/// `len` bytes zstd cannot shrink.
fn incompressible(len: usize) -> Vec<u8> {
    let mut state = 1u64;
    std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 32) as u8
    })
    .take(len)
    .collect()
}

#[tokio::test]
async fn a_zstd_write_of_a_blob_the_cas_already_holds_commits_minus_one() {
    let cluster = Cluster::start().await;
    let data = incompressible(16 * 1024 * 1024);
    let packed = zstd::bulk::compress(&data, 3).unwrap();

    assert_eq!(
        write_zstd(&cluster, &data, &packed, 16 * 1024)
            .await
            .unwrap(),
        packed.len() as i64
    );
    assert_eq!(
        write_zstd(&cluster, &data, &packed, 16 * 1024)
            .await
            .unwrap(),
        -1,
        "a compressed upload that ends early must not report the bytes it read"
    );
}

/// `ByteStream.Read` of `digest` as zstd from `offset`, decompressed.
async fn read_zstd(cluster: &Cluster, digest: &Digest, offset: i64) -> Vec<u8> {
    let mut stream =
        ByteStreamClient::with_interceptor(cluster.channel.clone(), cluster.auth.clone())
            .read(ReadRequest {
                resource_name: format!(
                    "compressed-blobs/zstd/{}/{}",
                    digest.hash, digest.size_bytes
                ),
                read_offset: offset,
                read_limit: 0,
            })
            .await
            .unwrap()
            .into_inner();
    let mut packed = Vec::new();
    while let Some(response) = stream.next().await {
        packed.extend(response.unwrap().data);
    }
    zstd::stream::decode_all(packed.as_slice()).unwrap()
}

#[tokio::test]
async fn zstd_blobs_are_stored_once_whatever_form_they_travel_in() {
    let cluster = Cluster::start().await;
    let data: Vec<u8> = (0..400_000u32)
        .flat_map(|i| (i % 97).to_le_bytes())
        .collect();
    let digest = digest_of(&data);
    let packed = zstd::bulk::compress(&data, 3).unwrap();

    assert_eq!(
        write_zstd(&cluster, &data, &packed, 1000).await.unwrap(),
        packed.len() as i64
    );
    assert_eq!(cluster.read(&digest).await, data);
    assert_eq!(read_zstd(&cluster, &digest, 0).await, data);
    assert_eq!(read_zstd(&cluster, &digest, 1000).await, data[1000..]);

    let small = b"batched as zstd, batched as zstd, batched as zstd".to_vec();
    let small_digest = digest_of(&small);
    let mut cas = ContentAddressableStorageClient::with_interceptor(
        cluster.channel.clone(),
        cluster.auth.clone(),
    );
    let updated = cas
        .batch_update_blobs(BatchUpdateBlobsRequest {
            requests: vec![batch_update_blobs_request::Request {
                digest: Some(small_digest.clone()),
                data: zstd::bulk::compress(&small, 3).unwrap(),
                compressor: 1,
            }],
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(updated.responses[0].status.as_ref().unwrap().code, 0);
    let read = cas
        .batch_read_blobs(BatchReadBlobsRequest {
            digests: vec![small_digest.clone(), digest.clone()],
            acceptable_compressors: vec![1],
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    for (response, expected) in read.responses.iter().zip([&small, &data]) {
        assert_eq!(response.compressor, 1);
        assert_eq!(
            &zstd::stream::decode_all(response.data.as_slice()).unwrap(),
            expected
        );
    }

    let bomb = vec![0u8; 1 << 20];
    let lie = Digest {
        size_bytes: 1000,
        ..digest_of(&bomb)
    };
    let refused = ByteStreamClient::with_interceptor(cluster.channel.clone(), cluster.auth.clone())
        .write(futures::stream::iter([WriteRequest {
            resource_name: format!(
                "uploads/e2e/compressed-blobs/zstd/{}/{}",
                lie.hash, lie.size_bytes
            ),
            write_offset: 0,
            finish_write: true,
            data: zstd::bulk::compress(&bomb, 3).unwrap(),
        }]))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::InvalidArgument);
}

/// Runs the `snapshot` binary against `cluster` with `token`.
async fn snapshot(cluster: &Cluster, token: &str, args: &[&str]) -> std::process::Output {
    tokio::process::Command::new(binary("RBE_SNAPSHOT_BIN"))
        .args(args)
        .env("FERRIS_ENDPOINT", &cluster.endpoint)
        .env("FERRIS_TOKEN", token)
        .output()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_block_image_pushed_twice_uploads_its_chunks_once_and_pulls_back_sparse() {
    use std::os::unix::fs::FileExt;
    const MIB: u64 = 1 << 20;
    let cluster = Cluster::start_with_token(Some("image-token")).await;
    let dir = tempfile::TempDir::new().unwrap();
    let image = dir.path().join("volume.raw");
    let file = std::fs::File::create(&image).unwrap();
    file.set_len(200 * MIB).unwrap();
    let head: Vec<u8> = (0u64..3 * MIB)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    file.write_all_at(&head, 0).unwrap();
    file.write_all_at(b"inode table", 150 * MIB).unwrap();
    drop(file);
    let push_args = [
        "image",
        "push",
        "--name",
        "e2e/vol",
        "--meta",
        "workspace=/w",
        image.to_str().unwrap(),
    ];
    let push = || snapshot(&cluster, "image-token", &push_args);

    let first = push().await;
    let first_log = String::from_utf8_lossy(&first.stderr);
    assert!(first.status.success(), "{first_log}");
    assert!(first_log.contains("2 chunks"), "{first_log}");
    assert!(first_log.contains("uploaded 2 new chunks"), "{first_log}");
    let second = push().await;
    let second_log = String::from_utf8_lossy(&second.stderr);
    assert!(second_log.contains("uploaded 0 new chunks"), "{second_log}");

    let target = dir.path().join("pulled.img");
    let pulled = tokio::process::Command::new(binary("RBE_SNAPSHOT_BIN"))
        .args([
            "image",
            "pull",
            "--name",
            "e2e/vol",
            target.to_str().unwrap(),
        ])
        .env("FERRIS_ENDPOINT", &cluster.endpoint)
        .env("FERRIS_TOKEN", "image-token")
        .env("FERRIS_API_URL", "http://127.0.0.1:1")
        .output()
        .await
        .unwrap();
    let pulled_log = String::from_utf8_lossy(&pulled.stderr);
    assert!(pulled.status.success(), "{pulled_log}");
    assert!(pulled_log.contains("no signed URLs"), "{pulled_log}");
    assert_eq!(
        String::from_utf8_lossy(&pulled.stdout).trim(),
        r#"{"workspace":"/w"}"#
    );
    assert_eq!(
        std::fs::read(&target).unwrap(),
        std::fs::read(&image).unwrap()
    );
    use std::os::unix::fs::MetadataExt;
    let allocated = std::fs::metadata(&target).unwrap().blocks() * 512;
    assert!(
        allocated < 40 * MIB,
        "the pulled image takes {allocated} bytes: its zeros must stay holes"
    );

    let denied = snapshot(
        &cluster,
        "wrong",
        &[
            "image",
            "pull",
            "--name",
            "e2e/vol",
            target.to_str().unwrap(),
        ],
    )
    .await;
    assert!(!denied.status.success(), "a wrong token must not pull");

    let unknown = snapshot(&cluster, "image-token", &["frobnicate"]).await;
    assert!(
        !unknown.status.success(),
        "a binary without a command must not look like it ran it"
    );
}

#[tokio::test]
async fn a_pull_copies_the_chunks_it_shares_with_its_base_and_fetches_the_rest() {
    use std::os::unix::fs::FileExt;
    const MIB: u64 = 1 << 20;
    let cluster = Cluster::start_with_token(Some("image-token")).await;
    let dir = tempfile::TempDir::new().unwrap();
    let image = dir.path().join("volume.raw");
    let file = std::fs::File::create(&image).unwrap();
    file.set_len(200 * MIB).unwrap();
    let head: Vec<u8> = (0u64..3 * MIB)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    file.write_all_at(&head, 0).unwrap();
    file.write_all_at(b"inode table", 150 * MIB).unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let endpoint = cluster.endpoint.as_str();
    let run = move |args: Vec<String>| async move {
        let output = tokio::process::Command::new(binary("RBE_SNAPSHOT_BIN"))
            .args(&args)
            .env("FERRIS_ENDPOINT", endpoint)
            .env("FERRIS_TOKEN", "image-token")
            .envs((args[1] == "pull").then_some(("FERRIS_API_URL", "http://127.0.0.1:1")))
            .output()
            .await
            .unwrap();
        let log = String::from_utf8_lossy(&output.stderr).to_string();
        assert!(output.status.success(), "{args:?}: {log}");
        log
    };
    let push = |name: &str| {
        let args = ["image", "push", "--name", name, image.to_str().unwrap()];
        run(args.map(String::from).to_vec())
    };
    push("e2e/v1").await;
    run(["image", "pull", "--name", "e2e/v1", &path("v1.img")]
        .map(String::from)
        .to_vec())
    .await;
    file.write_all_at(b"inode table, one round later", 150 * MIB)
        .unwrap();
    drop(file);
    push("e2e/v2").await;

    let log = run([
        "image",
        "pull",
        "--name",
        "e2e/v2",
        "--base",
        &path("v1.img"),
        &path("v2.img"),
    ]
    .map(String::from)
    .to_vec())
    .await;
    assert!(
        log.contains("of 2 chunks from S3, 1 from the base"),
        "{log}"
    );
    assert_eq!(
        std::fs::read(path("v2.img")).unwrap(),
        std::fs::read(&image).unwrap()
    );

    std::fs::write(path("v1.img"), b"").unwrap();
    std::fs::remove_file(path("v1.img.manifest")).unwrap();
    let log = run([
        "image",
        "pull",
        "--name",
        "e2e/v2",
        "--base",
        &path("v1.img"),
        &path("again.img"),
    ]
    .map(String::from)
    .to_vec())
    .await;
    assert!(log.contains("0 from the base"), "{log}");
    assert_eq!(
        std::fs::read(path("again.img")).unwrap(),
        std::fs::read(&image).unwrap()
    );
}

#[tokio::test]
async fn writing_a_blob_the_cas_already_holds_commits_its_full_size() {
    let cluster = Cluster::start().await;
    let data: Vec<u8> = (0..2 * 1024 * 1024).map(|i| (i % 251) as u8).collect();

    assert_eq!(
        cluster.write_in_chunks(&data, 64 * 1024).await.unwrap(),
        data.len() as i64
    );
    assert_eq!(
        cluster.write_in_chunks(&data, 64 * 1024).await.unwrap(),
        data.len() as i64,
        "the second upload of a stored blob must report the whole blob as committed"
    );
}

#[tokio::test]
async fn concurrent_writes_of_one_blob_each_commit_its_full_size() {
    let cluster = Cluster::start().await;
    let data: Vec<u8> = (0..2 * 1024 * 1024).map(|i| (i % 241) as u8).collect();

    let writes = (0..4).map(|_| cluster.write_in_chunks(&data, 64 * 1024));
    for committed in futures::future::join_all(writes).await {
        assert_eq!(committed.unwrap(), data.len() as i64);
    }
    assert_eq!(cluster.read(&digest_of(&data)).await, data);
}

#[tokio::test]
async fn a_write_offset_must_be_what_query_write_status_reports() {
    let cluster = Cluster::start().await;
    let data = b"resumable".to_vec();

    let error = cluster
        .write_in_one_request(&data[4..], 4)
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument, "{error}");

    cluster.write_in_one_request(&data, 0).await.unwrap();
    let digest = digest_of(&data);
    let resume_after_completion = WriteRequest {
        resource_name: format!("uploads/e2e/blobs/{}/{}", digest.hash, digest.size_bytes),
        write_offset: digest.size_bytes,
        finish_write: true,
        data: Vec::new(),
    };
    let committed =
        ByteStreamClient::with_interceptor(cluster.channel.clone(), cluster.auth.clone())
            .write(futures::stream::iter([resume_after_completion]))
            .await
            .unwrap()
            .into_inner()
            .committed_size;
    assert_eq!(committed, digest.size_bytes);
}

#[tokio::test]
async fn an_action_whose_client_reconnects_is_cached_and_waitable() {
    let cluster = Cluster::start().await;
    let action = TestAction::bash("sleep 1; echo hi > out.txt", &["out.txt"]);

    let mut execute = cluster.submit(&action).await.unwrap();
    let name = execute.message().await.unwrap().unwrap().name;
    drop(execute);

    let response = cluster.wait(name).await.unwrap();
    let result = response.result.unwrap();
    assert_eq!(result.exit_code, 0, "{}", cluster.logs());
    assert_eq!(result.output_files.len(), 1, "{}", cluster.logs());
    let cached = cluster.cached_result(&action).await.unwrap_or_else(|e| {
        panic!(
            "the result of a reconnected client is not cached: {e}\n{}",
            cluster.logs()
        )
    });
    assert_eq!(cached.output_files, result.output_files);
}

#[tokio::test]
async fn a_stdout_above_the_inline_threshold_comes_back_by_digest() {
    const SIZE: usize = 3 * 1024 * 1024;
    let cluster = Cluster::start().await;
    let action = TestAction::bash(&format!("head -c {SIZE} /dev/zero | tr '\\0' x"), &[]);

    let result = cluster.execute(&action).await.unwrap().result.unwrap();

    assert_eq!(result.exit_code, 0, "{}", cluster.logs());
    assert!(
        result.stdout_raw.is_empty(),
        "{} bytes inline",
        result.stdout_raw.len()
    );
    let digest = result
        .stdout_digest
        .clone()
        .expect("stdout stored in the CAS");
    assert_eq!(digest.size_bytes, SIZE as i64);
    assert_eq!(cluster.read(&digest).await, vec![b'x'; SIZE]);
}

/// A finished build as a previous server process leaves it on disk, ended
/// `hours_ago` and padded to about one MB. Returns its end.
fn write_finished_build(
    bes: &std::path::Path,
    id: &str,
    hours_ago: i64,
) -> chrono::DateTime<chrono::Utc> {
    let end = chrono::Utc::now() - chrono::Duration::hours(hours_ago);
    let summary = rbe_bes::models::BuildSummary {
        invocation_id: id.to_string(),
        start_time: Some((end - chrono::Duration::minutes(1)).to_rfc3339()),
        end_time: Some(end.to_rfc3339()),
        ..Default::default()
    };
    let dir = bes.join(id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("events.jsonl"), "{}\n").unwrap();
    std::fs::write(
        dir.join("summary.json"),
        serde_json::to_vec(&summary).unwrap(),
    )
    .unwrap();
    std::fs::write(dir.join("padding"), vec![1u8; 1 << 20]).unwrap();
    end
}

/// The body of `GET path` on the server's HTTP port.
async fn http_get(port: u16, path: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    stream
        .write_all(format!("GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

/// Starts a server alone on `dir`, retrying on other ports like the
/// clusters do.
async fn start_bes_server(dir: &tempfile::TempDir, env: &[(&str, &str)]) -> (Child, u16) {
    let mut failures = Vec::new();
    loop {
        match start_server(dir, None, None, env).await {
            Ok((server, _, _, http_port)) => return (server, http_port),
            Err(failure) if failures.len() + 1 < SERVER_START_ATTEMPTS => failures.push(failure),
            Err(failure) => {
                failures.push(failure);
                panic!("the server did not start:\n{}", failures.join("\n---\n"));
            }
        }
    }
}

/// Waits until `done` holds, polling every 200 ms for up to 90 s: the server
/// checks whether a retention pass is due every 30 s.
async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn the_probes_and_metrics_answer_with_the_proxy_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, http_port) = start_bes_server(&dir, &[("FERRIS_PROXY_ENABLED", "false")]).await;

    let health = http_get(http_port, "/healthz").await;
    assert!(health.starts_with("HTTP/1.0 200"), "{health}");
    assert!(health.ends_with("ok"), "{health}");
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let ready = http_get(http_port, "/readyz").await;
        if ready.starts_with("HTTP/1.0 200") && ready.ends_with("ready") {
            break;
        }
        assert!(Instant::now() < deadline, "{ready}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let metrics = http_get(http_port, "/metrics").await;
    assert!(metrics.starts_with("HTTP/1.0 200"), "{metrics}");
    assert!(metrics.contains("# TYPE rbe_"), "{metrics}");
}

#[tokio::test]
async fn the_bes_size_cap_evicts_the_oldest_builds_and_its_floor_outlives_a_restart() {
    let dir = tempfile::TempDir::new().unwrap();
    let bes = dir.path().join("bes");
    let ends: Vec<_> = [("old-1", 72), ("old-2", 48), ("new-1", 24), ("new-2", 1)]
        .into_iter()
        .map(|(id, hours_ago)| write_finished_build(&bes, id, hours_ago))
        .collect();
    let env = [
        ("FERRIS_BES_MAX_SIZE_GB", "0.0033"),
        ("FERRIS_BES_RETENTION_INTERVAL_SECS", "1"),
    ];

    let (server, http_port) = start_bes_server(&dir, &env).await;
    let floor_path = bes.join(".retention-floor");
    eventually("the size cap set a floor", || floor_path.exists()).await;
    eventually("the two oldest builds are gone", || {
        !bes.join("old-1").exists() && !bes.join("old-2").exists()
    })
    .await;
    assert!(bes.join("new-1").exists() && bes.join("new-2").exists());
    let floor =
        chrono::DateTime::parse_from_rfc3339(std::fs::read_to_string(&floor_path).unwrap().trim())
            .unwrap();
    assert!(ends[1] < floor && floor < ends[2], "floor {floor}");
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let metrics = http_get(http_port, "/metrics").await;
        let size: f64 = metrics
            .lines()
            .find_map(|line| line.strip_prefix("rbe_bes_disk_size_bytes "))
            .expect("rbe_bes_disk_size_bytes is exported")
            .trim()
            .parse()
            .unwrap();
        if size <= 3.3e6 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{size} bytes left, above the cap"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    drop(server);

    write_finished_build(&bes, "late-old", 60);
    let (_server, _) = start_bes_server(&dir, &[("FERRIS_BES_RETENTION_INTERVAL_SECS", "1")]).await;
    eventually(
        "the persisted floor removes a build that ended before it",
        || !bes.join("late-old").exists(),
    )
    .await;
    assert!(bes.join("new-1").exists() && bes.join("new-2").exists());
}

/// Small and large blobs for [`many_reads_at_once`], uploaded to the server
/// on `channel`.
async fn upload_read_load(channel: Channel) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let small: Vec<Vec<u8>> = (0..2000)
        .map(|i| format!("small blob {i}").repeat(64).into_bytes())
        .collect();
    let large: Vec<Vec<u8>> = (0..8u64)
        .map(|i| {
            let mut data = vec![(i % 251) as u8; 6 << 20];
            data[..8].copy_from_slice(&i.to_le_bytes());
            data
        })
        .collect();
    let mut cas = ContentAddressableStorageClient::new(channel)
        .max_decoding_message_size(usize::MAX)
        .max_encoding_message_size(usize::MAX);
    for chunk in small.chunks(500).chain(large.chunks(4)) {
        let requests = chunk
            .iter()
            .map(|data| batch_update_blobs_request::Request {
                digest: Some(digest_of(data)),
                data: data.clone(),
                compressor: 0,
            })
            .collect();
        cas.batch_update_blobs(BatchUpdateBlobsRequest {
            requests,
            ..Default::default()
        })
        .await
        .unwrap();
    }
    (small, large)
}

/// Runs every read at once and fails with the first error of those that did
/// not return their blob.
async fn many_reads_at_once(reads: Vec<futures::future::BoxFuture<'_, Result<usize, String>>>) {
    let total = reads.len();
    let failures: Vec<String> = futures::future::join_all(reads)
        .await
        .into_iter()
        .filter_map(Result::err)
        .collect();
    assert!(
        failures.is_empty(),
        "{} of {total} reads failed, first: {:?}",
        failures.len(),
        failures.first()
    );
}

/// A worker that starts with a full queue sends the CAS requests of all its
/// first actions at once over one connection. The server holds the small
/// DATA frames of hundreds of unary reads at a time without closing the
/// connection (`GOAWAY ENHANCE_YOUR_CALM "too_many_data_frames"`), which
/// before took the ByteStream reads sharing it down too.
#[tokio::test]
async fn the_server_takes_hundreds_of_reads_at_once_on_one_connection() {
    let dir = tempfile::TempDir::new().unwrap();
    let (_server, _, channel, _) = start_server(&dir, None, None, &[]).await.unwrap();
    let (small, large) = upload_read_load(channel.clone()).await;

    let cas =
        ContentAddressableStorageClient::new(channel.clone()).max_decoding_message_size(usize::MAX);
    let byte_stream = ByteStreamClient::new(channel).max_decoding_message_size(usize::MAX);
    let mut reads = Vec::new();
    for data in &small {
        let mut cas = cas.clone();
        let request = BatchReadBlobsRequest {
            digests: vec![digest_of(data)],
            ..Default::default()
        };
        reads.push(
            async move {
                let response = cas
                    .batch_read_blobs(request)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(response.into_inner().responses[0].data.len())
            }
            .boxed(),
        );
    }
    for data in &large {
        let mut byte_stream = byte_stream.clone();
        let digest = digest_of(data);
        let request = ReadRequest {
            resource_name: format!("blobs/{}/{}", digest.hash, digest.size_bytes),
            ..Default::default()
        };
        reads.push(
            async move {
                let mut stream = byte_stream
                    .read(request)
                    .await
                    .map_err(|e| e.to_string())?
                    .into_inner();
                let mut size = 0;
                while let Some(chunk) = stream.message().await.map_err(|e| e.to_string())? {
                    size += chunk.data.len();
                }
                Ok(size)
            }
            .boxed(),
        );
    }
    many_reads_at_once(reads).await;
}

/// The worker's CAS client keeps those reads whole even against a server
/// that still sheds such a connection, as one with an adaptive HTTP/2 window
/// does: it caps the requests in flight on a connection and retries reads
/// that a transport failure cut off.
#[tokio::test]
async fn the_cas_client_reads_hundreds_of_blobs_at_once_from_a_server_that_sheds_floods() {
    use rbe_core::types::DigestInfo;
    use rbe_storage::cas::backends::grpc::GrpcCasBackend;
    use rbe_storage::cas::CasBackend;

    let dir = tempfile::TempDir::new().unwrap();
    let (_server, endpoint, channel, _) = start_server(
        &dir,
        None,
        None,
        &[("FERRIS_HTTP2_ADAPTIVE_WINDOW", "true")],
    )
    .await
    .unwrap();
    let (small, large) = upload_read_load(channel).await;

    let client = GrpcCasBackend::new(&endpoint, BearerAuth::default())
        .await
        .unwrap();
    let digest = |data: &Vec<u8>| {
        let d = digest_of(data);
        DigestInfo::new(&d.hash, d.size_bytes).unwrap()
    };
    let mut reads = Vec::new();
    for data in &small {
        let client = &client;
        let digest = digest(data);
        reads.push(
            async move {
                match client.read(&digest).await.map_err(|e| e.to_string())? {
                    Some(blob) => Ok(blob.len()),
                    None => Err(format!("{} came back missing", digest.hash_to_string())),
                }
            }
            .boxed(),
        );
    }
    for data in &large {
        let client = &client;
        let digest = digest(data);
        reads.push(
            async move {
                let mut stream = client
                    .read_stream(&digest, 0, None)
                    .await
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("{} came back missing", digest.hash_to_string()))?;
                let mut size = 0;
                while let Some(chunk) = stream.next().await {
                    size += chunk.map_err(|e| e.to_string())?.len();
                }
                Ok(size)
            }
            .boxed(),
        );
    }
    many_reads_at_once(reads).await;
}

/// Materializes a node_modules-shaped tree (2,000 directories of 6 small
/// files) from a running server over gRPC with an empty blob cache, with one
/// read per blob and with the small reads batched, three rounds each.
/// `bazel test //:e2e_test --test_arg=--ignored --test_arg=bench_
/// --test_arg=--nocapture --test_output=streamed`
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn bench_materialize_a_wide_tree_from_the_server() {
    use prost::bytes::Bytes;
    use rbe_core::types::DigestInfo;
    use rbe_proto::build::bazel::remote::execution::v2::FileNode;
    use rbe_storage::cas::backends::grpc::GrpcCasBackend;
    use rbe_storage::cas::backends::DiskBackend;
    use rbe_storage::cas::CasBackend;
    use rbe_worker::materializer::{Materializer, MaterializerConfig};
    use std::sync::Arc;

    let dir = tempfile::TempDir::new().unwrap();
    let (_server, endpoint, _, _) = start_server(&dir, None, None, &[]).await.unwrap();
    let client = Arc::new(
        GrpcCasBackend::new(&endpoint, BearerAuth::default())
            .await
            .unwrap(),
    );
    let info = |d: &Digest| DigestInfo::new(&d.hash, d.size_bytes).unwrap();
    let mut blobs: Vec<(DigestInfo, Bytes)> = Vec::new();
    let mut children = Vec::new();
    for d in 0..2_000 {
        let mut files = Vec::new();
        for f in 0..6 {
            let content = format!("module.exports = {{ dir: {d}, file: {f} }};\n").repeat(40);
            let digest = digest_of(content.as_bytes());
            blobs.push((info(&digest), Bytes::from(content)));
            files.push(FileNode {
                name: format!("f{f}.js"),
                digest: Some(digest),
                is_executable: false,
                node_properties: None,
            });
        }
        let encoded = Directory {
            files,
            ..Default::default()
        }
        .encode_to_vec();
        let digest = digest_of(&encoded);
        blobs.push((info(&digest), Bytes::from(encoded)));
        children.push(DirectoryNode {
            name: format!("d{d:05}"),
            digest: Some(digest),
        });
    }
    let root = Directory {
        directories: children,
        ..Default::default()
    }
    .encode_to_vec();
    let root_digest = digest_of(&root);
    blobs.push((info(&root_digest), Bytes::from(root)));
    for chunk in blobs.chunks(500) {
        for (digest, outcome) in client.batch_write(chunk).await.unwrap() {
            outcome.unwrap_or_else(|e| panic!("upload {}: {e}", digest.hash_to_string()));
        }
    }

    for round in 0..3 {
        for (mode, batch_blob_max_bytes) in [("one read per blob", 0), ("batched", 1 << 20)] {
            let cache = DiskBackend::new(
                dir.path()
                    .join(format!("cache-{round}-{batch_blob_max_bytes}")),
            )
            .await
            .unwrap()
            .without_fsync();
            let config = MaterializerConfig {
                max_concurrent_downloads: 32,
                batch_blob_max_bytes,
                ..MaterializerConfig::from_env()
            };
            let materializer = Materializer::new(client.clone(), Arc::new(cache), config);
            let execroot = dir
                .path()
                .join(format!("exec-{round}-{batch_blob_max_bytes}"));
            let started = Instant::now();
            let stats = materializer
                .materialize_directory_recursive(&info(&root_digest), &execroot)
                .await
                .unwrap();
            eprintln!(
                "BENCH {mode}, round {round}: {:?} for {} files in {} directories",
                started.elapsed(),
                stats.file_count,
                stats.dir_count
            );
        }
    }
}
