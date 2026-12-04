//! The FerrisRBE server process: every gRPC service (REAPI CAS, Action
//! Cache, ByteStream, Execution, Capabilities, Remote Asset, worker control
//! and BES) on one port, and the HTTP surface (BES API, embedded UI,
//! pull-through proxy, MCP, metrics and probes) on another.
//!
//! Both listeners open before any store has loaded its state from disk.
//! Each store rebuilds its in-memory index in the background behind a
//! readiness gate, so `/healthz` answers from the first second while
//! `/readyz` holds traffic until every index reflects the PVC.
//!
//! With `FERRIS_LEADER_LEASE` several replicas run and one leads (see
//! [`leader`] and [`rbe_core::role`]); with an S3 bucket the BES is journaled there
//! and followed by the standbys (see [`rbe_bes::journal`]).
//!
//! `SIGTERM` hands the lease back, refuses new executions for up to
//! `FERRIS_SHUTDOWN_EXECUTION_DRAIN_SECS` while the running ones finish, ends
//! every long-lived stream so its client reconnects to the next leader, then
//! drains both listeners and flushes pending counters before exit. Workers
//! keep running what is left and the next leader adopts it.

pub mod action_cache_service;
pub mod audit;
pub mod auth;
pub mod autoscale;
pub(crate) mod aws;
pub mod byte_stream;
pub mod capabilities_service;
pub mod cas_service;
pub mod compression;
pub mod critical_actions;
pub mod edition;
pub mod execution_service;
pub mod image_gc;
pub mod leader;
pub mod nodes;
pub mod prefetch;
mod probes;
pub mod remote_asset_service;
pub mod request_metadata;
pub mod snapshot;
pub mod spot;
pub mod worker_service;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use include_dir::Dir;
use std::future::IntoFuture;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Identity, Server, ServerTlsConfig};
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::timeout::TimeoutLayer;
use tracing::{error, info, warn};

use rbe_bes::archive::Archive;
use rbe_bes::journal::Journal;
use rbe_bes::{with_embedded_ui, BesApi, BesConfig, BesService, BesStorage, LiveBus};
use rbe_core::env::parsed_or;
use rbe_kube::Kube;
use rbe_sandbox::sandbox;

use leader::{ElectionConfig, Elector};
use rbe_core::readiness::Readiness;
use rbe_core::role::{Role, RoleControl};
use rbe_core::tenant::TenantCaps;
use rbe_execution::engine::ExecutionEngine;
use rbe_execution::results::ResultsStore;
use rbe_execution::scheduler::MultiLevelScheduler;
use rbe_execution::state_machine::StateMachineManager;
use rbe_fleet::WorkerRegistry;
use rbe_metrics::Metrics;
use rbe_proxy::{ProxyConfig, ProxyState, PullThroughCache};
use rbe_storage::cache::action_cache::ActionCacheStore;
use rbe_storage::cache::action_cache_log::ActionCacheLog;
use rbe_storage::cache::disk_action_cache::DiskActionCache;
use rbe_storage::cache::object_action_cache::ObjectActionCache;
use rbe_storage::cache::tiered_action_cache::TieredActionCache;
use rbe_storage::cas::backends::{
    BackfillOutcome, DiskBackend, ObjectStoreBackend, RefreshOutcome, TieredBackend,
};
use rbe_storage::cas::SharedCasBackend;

/// A UI or API request that runs longer than this is answered 408; the
/// proxy streams large artifacts but every read is bounded well below it.
const HTTP_REQUEST_TIMEOUT_SECS: u64 = 300;

/// After the shutdown signal, in-flight requests get this long to finish
/// before the process exits on its own; the kubelet's grace period is the
/// hard limit.
const SHUTDOWN_DRAIN_SECS: u64 = 30;

/// How often in-memory proxy download counters are persisted to their
/// sidecars. A crash loses at most one interval of counts.
const DOWNLOAD_FLUSH_INTERVAL: Duration = Duration::from_secs(60);

/// How often CAS size and entry count are published as metrics.
const CAS_STATS_INTERVAL: Duration = Duration::from_secs(30);
/// How often the execution queue and fleet gauges are sampled.
const EXECUTION_LOAD_INTERVAL: Duration = Duration::from_secs(10);

/// Listener addresses, storage layout and cache budgets of the server.
#[derive(Debug, Clone)]
pub struct RbeServerConfig {
    /// Interface both listeners bind to.
    pub bind_address: String,
    /// gRPC: CAS, ActionCache, ByteStream, Remote Asset, Execution, Worker, BES.
    pub port: u16,
    /// HTTP: BES API, embedded UI, pull-through proxy, metrics and probes.
    pub http_port: u16,
    /// PVC root; the CAS, ActionCache, proxy and BES live under it.
    pub cache_dir: String,
    /// Disk budget of the CAS, in GiB; least recently used blobs are evicted past it.
    pub cas_max_size_gb: u64,
    /// GiB of that budget blobs of `cas_large_blob_bytes` or more never
    /// take from the smaller ones ([`DiskBackend::with_small_blob_reserve`]);
    /// `0` evicts by recency alone.
    pub cas_small_reserve_gb: u64,
    pub cas_large_blob_bytes: u64,
    /// Disk budget of the Action Cache, in GiB.
    pub ac_max_size_gb: u64,
    /// Age after which an Action Cache entry is treated as a miss.
    pub ac_ttl_secs: u64,
    /// Entries held by the in-memory Action Cache in front of the disk.
    pub l1_cache_capacity: usize,
    pub l1_cache_ttl_secs: u64,
    /// S3 bucket behind the disk CAS and Action Cache ([`TieredBackend`],
    /// [`TieredActionCache`]); `None` keeps both on disk only.
    pub cas_s3_bucket: Option<String>,
    /// Key prefix of the CAS and Action Cache objects in [`Self::cas_s3_bucket`].
    pub cas_s3_prefix: String,
    /// Uploads in flight while the S3 tier of the CAS and of the Action
    /// Cache is backfilled from disk, and while the BES is bootstrapped from
    /// or backfilled into its archive.
    pub cas_s3_backfill_concurrency: usize,
    /// Backfill the S3 tier of the CAS and Action Cache from disk after
    /// startup. Writes reach S3 since the tier exists, so this only matters
    /// once, for a disk older than the tier; it lists the whole bucket.
    pub cas_s3_backfill: bool,
    /// Age of an S3 copy of a blob past which the refresh renews it if the
    /// disk used it within that age, so the bucket lifecycle, which expires
    /// by age, keeps the blobs in use; the leader renews the warm images it
    /// serves past the same age. Shorter than the lifecycle by enough
    /// refreshes to survive a failed one; `None` disables it.
    pub cas_s3_refresh_after: Option<Duration>,
    /// Interval between two refreshes (`FERRIS_CAS_S3_REFRESH_EVERY_SECS`).
    pub cas_s3_refresh_every: Duration,
    /// The most actions each tenant runs at once (`FERRIS_TENANT_MAX_RUNNING`).
    pub tenant_caps: TenantCaps,
    /// UI bundle served at `/`; `None` serves the API only.
    pub ui_assets: Option<&'static Dir<'static>>,
    /// Journal the BES in [`Self::cas_s3_bucket`] and follow it as a
    /// standby; ignored without a bucket.
    pub bes_journal: bool,
    /// Longest wait before journaled events are flushed and acknowledged.
    pub bes_journal_flush: Duration,
    /// How often a replica reads the journal for segments of the others.
    pub bes_journal_follow: Duration,
    /// How often a standby imports the archived builds it lacks.
    pub bes_archive_sync: Duration,
    /// After `SIGTERM`, how long running executions get to finish before
    /// the streams are cut. It also gives the next leader time to become
    /// reachable: cut earlier, clients and workers fail to reconnect and
    /// their gRPC backoff grows to tens of seconds.
    pub execution_drain: Duration,
    /// How long a new leader waits before dispatching, so the workers of
    /// the previous one report the executions they kept running first. It
    /// must outlast the previous leader's [`Self::execution_drain`], after
    /// which the workers reconnect.
    pub execution_adoption_window: Duration,
}

/// The caps of `FERRIS_TENANT_MAX_RUNNING`, logging the entries that do not
/// parse.
fn tenant_caps_from_env() -> TenantCaps {
    let (caps, invalid) =
        TenantCaps::parse(&rbe_core::env::var("FERRIS_TENANT_MAX_RUNNING").unwrap_or_default());
    if !invalid.is_empty() {
        warn!(
            "FERRIS_TENANT_MAX_RUNNING: ignoring {:?}; entries are tenant=n or *=n",
            invalid
        );
    }
    caps
}

impl RbeServerConfig {
    /// Configuration from the `FERRIS_*` environment, with the [`Default`]
    /// values for anything unset.
    pub fn from_env() -> Self {
        Self {
            bind_address: rbe_core::env::var("FERRIS_BIND_ADDRESS")
                .unwrap_or_else(|_| "0.0.0.0".to_string()),
            port: parsed_or("FERRIS_PORT", 9094),
            http_port: parsed_or("FERRIS_HTTP_PORT", 8080),
            cache_dir: rbe_core::env::var("FERRIS_CACHE_DIR")
                .unwrap_or_else(|_| "/data".to_string()),
            cas_max_size_gb: parsed_or("FERRIS_CACHE_MAX_SIZE_GB", 100),
            cas_small_reserve_gb: parsed_or("FERRIS_CACHE_SMALL_RESERVE_GB", 0),
            cas_large_blob_bytes: parsed_or("FERRIS_CACHE_LARGE_BLOB_BYTES", 1 << 20),
            ac_max_size_gb: parsed_or("FERRIS_CACHE_AC_MAX_SIZE_GB", 10),
            ac_ttl_secs: parsed_or("FERRIS_CACHE_AC_TTL_SECS", 3600),
            l1_cache_capacity: parsed_or("FERRIS_L1_CACHE_CAPACITY", 100_000),
            l1_cache_ttl_secs: parsed_or("FERRIS_L1_CACHE_TTL_SECS", 3600),
            cas_s3_bucket: rbe_core::env::non_empty("FERRIS_CAS_S3_BUCKET"),
            cas_s3_prefix: rbe_core::env::var("FERRIS_CAS_S3_PREFIX").unwrap_or_default(),
            cas_s3_backfill_concurrency: parsed_or("FERRIS_CAS_S3_BACKFILL_CONCURRENCY", 16),
            cas_s3_backfill: parsed_or("FERRIS_CAS_S3_BACKFILL", false),
            tenant_caps: tenant_caps_from_env(),
            cas_s3_refresh_after: Some(parsed_or(
                "FERRIS_CAS_S3_REFRESH_AFTER_SECS",
                20 * 24 * 60 * 60,
            ))
            .filter(|secs| *secs > 0)
            .map(Duration::from_secs),
            cas_s3_refresh_every: Duration::from_secs(
                parsed_or("FERRIS_CAS_S3_REFRESH_EVERY_SECS", 24 * 60 * 60).max(60),
            ),
            ui_assets: None,
            bes_journal: parsed_or("FERRIS_BES_JOURNAL", true),
            bes_journal_flush: Duration::from_millis(parsed_or(
                "FERRIS_BES_JOURNAL_FLUSH_MS",
                1000,
            )),
            bes_journal_follow: Duration::from_millis(parsed_or(
                "FERRIS_BES_JOURNAL_FOLLOW_MS",
                1000,
            )),
            bes_archive_sync: Duration::from_secs(parsed_or("FERRIS_BES_ARCHIVE_SYNC_SECS", 600)),
            execution_drain: Duration::from_secs(parsed_or(
                "FERRIS_SHUTDOWN_EXECUTION_DRAIN_SECS",
                5,
            )),
            execution_adoption_window: Duration::from_secs(parsed_or(
                "FERRIS_EXECUTION_ADOPTION_WINDOW_SECS",
                10,
            )),
        }
    }
}

impl Default for RbeServerConfig {
    fn default() -> Self {
        Self {
            bind_address: "0.0.0.0".to_string(),
            port: 9094,
            http_port: 8080,
            cache_dir: "/data".to_string(),
            cas_max_size_gb: 100,
            cas_small_reserve_gb: 0,
            cas_large_blob_bytes: 1 << 20,
            ac_max_size_gb: 10,
            ac_ttl_secs: 3600,
            l1_cache_capacity: 100_000,
            l1_cache_ttl_secs: 3600,
            cas_s3_bucket: None,
            cas_s3_prefix: String::new(),
            cas_s3_backfill_concurrency: 16,
            cas_s3_backfill: false,
            tenant_caps: TenantCaps::default(),
            cas_s3_refresh_after: Some(Duration::from_secs(20 * 24 * 60 * 60)),
            cas_s3_refresh_every: Duration::from_secs(24 * 60 * 60),
            ui_assets: None,
            bes_journal: true,
            bes_journal_flush: Duration::from_secs(1),
            bes_journal_follow: Duration::from_secs(1),
            bes_archive_sync: Duration::from_secs(600),
            execution_drain: Duration::from_secs(5),
            execution_adoption_window: Duration::from_secs(10),
        }
    }
}

/// A configured server whose stores are open but not yet loaded; [`run`]
/// starts the listeners and the background warm-ups.
///
/// [`run`]: RbeServer::run
pub struct RbeServer {
    config: RbeServerConfig,
    cas_backend: Arc<DiskBackend>,
    /// What the services read and write: [`Self::cas_backend`], alone or in
    /// front of S3.
    cas: SharedCasBackend,
    /// The disk-and-S3 CAS and its S3 tier, when S3 is configured.
    cas_tiers: Option<(Arc<TieredBackend>, Arc<ObjectStoreBackend>)>,
    /// The disk-and-S3 Action Cache and its S3 tier, when S3 is configured.
    action_cache_tiers: Option<(Arc<TieredActionCache>, Arc<ObjectActionCache>)>,
    action_cache: Arc<DiskActionCache>,
    /// What the services read and write: [`Self::action_cache`], alone or in
    /// front of S3.
    action_cache_store: Arc<dyn ActionCacheStore>,
    action_cache_log: Arc<ActionCacheLog>,
    proxy_cache: Arc<PullThroughCache>,
    metrics: Arc<Metrics>,
    scheduler: Arc<MultiLevelScheduler>,
    state_manager: Arc<StateMachineManager>,
    worker_registry: Arc<WorkerRegistry>,
    results_store: Arc<ResultsStore>,
    execution_engine: Arc<ExecutionEngine>,
    bes_config: BesConfig,
    bes_storage: BesStorage,
    live_bus: LiveBus,
    role: Role,
    role_control: Arc<RoleControl>,
    elector: Option<Arc<Elector>>,
    /// The BES journal and archive, when S3 is configured.
    durable_bes: Option<DurableBes>,
}

/// The BES in S3: the journal of live streams and the archive of finished
/// builds, with the ids of the builds to archive as they are written out.
struct DurableBes {
    journal: Arc<Journal>,
    archive: Arc<Archive>,
    evicted: tokio::sync::mpsc::UnboundedReceiver<String>,
}

/// Samples the scheduler queue and the worker fleet into the `rbe_execution_*`
/// and `rbe_worker*` gauges, which drive the worker autoscaler.
fn spawn_execution_load_collector(
    scheduler: Arc<MultiLevelScheduler>,
    registry: Arc<WorkerRegistry>,
    metrics: Arc<Metrics>,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(EXECUTION_LOAD_INTERVAL);
        loop {
            interval.tick().await;
            metrics.record_execution_load(scheduler.queued_len(), registry.load());
            metrics.record_tenant_actions(&scheduler.tenant_load());
        }
    });
}

/// Items between two progress lines of an S3 backfill.
const BACKFILL_PROGRESS_EVERY: u64 = 10_000;

/// Counts what one S3 backfill did, for its progress and summary lines.
struct BackfillProgress {
    /// What is being backfilled, as the log lines name it.
    what: &'static str,
    started: std::time::Instant,
    uploaded: AtomicU64,
    evicted: AtomicU64,
    failed: AtomicU64,
    bytes: AtomicU64,
}

impl BackfillProgress {
    fn new(what: &'static str) -> Self {
        Self {
            what,
            started: std::time::Instant::now(),
            uploaded: AtomicU64::new(0),
            evicted: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        }
    }

    /// Counts one item and returns its metric label; logs every
    /// [`BACKFILL_PROGRESS_EVERY`] items.
    fn record(&self, outcome: BackfillOutcome, bytes: u64) -> &'static str {
        let (counter, label) = match outcome {
            BackfillOutcome::Uploaded => {
                self.bytes.fetch_add(bytes, Relaxed);
                (&self.uploaded, "uploaded")
            }
            BackfillOutcome::Evicted => (&self.evicted, "evicted"),
            BackfillOutcome::Failed => (&self.failed, "failed"),
        };
        counter.fetch_add(1, Relaxed);
        let handled =
            self.uploaded.load(Relaxed) + self.evicted.load(Relaxed) + self.failed.load(Relaxed);
        if handled.is_multiple_of(BACKFILL_PROGRESS_EVERY) {
            info!(
                "S3 backfill of {}: {} handled, {} uploaded ({} bytes)",
                self.what,
                handled,
                self.uploaded.load(Relaxed),
                self.bytes.load(Relaxed)
            );
        }
        label
    }

    fn finish(&self) {
        info!(
            "S3 backfill of {} done in {:?}: {} uploaded ({} bytes), {} evicted meanwhile, {} failed",
            self.what,
            self.started.elapsed(),
            self.uploaded.load(Relaxed),
            self.bytes.load(Relaxed),
            self.evicted.load(Relaxed),
            self.failed.load(Relaxed)
        );
    }
}

/// Uploads to S3 the blobs only the disk holds (see
/// [`TieredBackend::backfill`]), counting each in `rbe_cas_backfill_*`. A
/// failed listing skips it until the next start.
async fn backfill_cas(
    tiered: &TieredBackend,
    remote: &ObjectStoreBackend,
    concurrency: usize,
    metrics: &Metrics,
) {
    let progress = BackfillProgress::new("the CAS");
    let stored = match remote.stored_digests().await {
        Ok(stored) => stored,
        Err(e) => {
            warn!(
                "S3 backfill of the CAS skipped, the bucket listing failed: {}",
                e
            );
            return;
        }
    };
    info!(
        "S3 backfill of the CAS: {} blobs in S3, listed in {:?}; uploading the ones only the disk holds",
        stored.len(),
        progress.started.elapsed()
    );
    tiered
        .backfill(&stored, concurrency, |outcome, size| {
            metrics.record_cas_backfill(progress.record(outcome, size), size);
        })
        .await;
    progress.finish();
}

/// Renews the S3 blobs older than `refresh_after` that the disk used
/// within it (see [`TieredBackend::refresh`]), then uploads again the blobs
/// the disk used within it that S3 no longer lists at all (see
/// [`TieredBackend::reupload_lost`]), counting each in
/// `rbe_cas_s3_refresh_*`. A listing that fails midway ends the round; the
/// next one starts over.
async fn refresh_cas(
    tiered: &TieredBackend,
    remote: &ObjectStoreBackend,
    refresh_after: Duration,
    concurrency: usize,
    metrics: &Metrics,
) {
    let started = std::time::Instant::now();
    let cutoff = std::time::SystemTime::now() - refresh_after;
    let listing_failed = AtomicBool::new(false);
    let stale = remote
        .stored_before(cutoff.into())
        .take_while(|listed| {
            let ok = match listed {
                Ok(_) => true,
                Err(e) => {
                    warn!(
                        "S3 refresh of the CAS stopped, the bucket listing failed: {}",
                        e
                    );
                    listing_failed.store(true, Relaxed);
                    false
                }
            };
            std::future::ready(ok)
        })
        .filter_map(|listed| std::future::ready(listed.ok()));
    let counts: [AtomicU64; 4] = Default::default();
    let uploaded_bytes = AtomicU64::new(0);
    tiered
        .refresh(stale, cutoff, concurrency, |outcome, size| {
            let (slot, label) = match outcome {
                RefreshOutcome::Renewed => (0, "refreshed"),
                RefreshOutcome::Uploaded => (1, "refreshed"),
                RefreshOutcome::Unused => (2, "unused"),
                RefreshOutcome::Failed => (3, "failed"),
            };
            counts[slot].fetch_add(1, Relaxed);
            let uploaded = if outcome == RefreshOutcome::Uploaded {
                size
            } else {
                0
            };
            uploaded_bytes.fetch_add(uploaded, Relaxed);
            metrics.record_cas_refresh(label, uploaded);
        })
        .await;
    let lost = AtomicU64::new(0);
    if !listing_failed.load(Relaxed) {
        match remote.stored_digests().await {
            Ok(stored) => {
                tiered
                    .reupload_lost(
                        &stored,
                        cutoff,
                        concurrency,
                        |outcome, size| match outcome {
                            BackfillOutcome::Uploaded => {
                                lost.fetch_add(1, Relaxed);
                                uploaded_bytes.fetch_add(size, Relaxed);
                                metrics.record_cas_refresh("reuploaded", size);
                            }
                            BackfillOutcome::Evicted => {}
                            BackfillOutcome::Failed => {
                                counts[3].fetch_add(1, Relaxed);
                                metrics.record_cas_refresh("failed", 0);
                            }
                        },
                    )
                    .await;
                metrics.record_cas_refresh_done();
            }
            Err(e) => warn!(
                "S3 refresh of the CAS skipped the blobs S3 lost, the bucket listing failed: {}",
                e
            ),
        }
    }
    info!(
        "S3 refresh of the CAS done in {:?}: {} blobs older than {:?} renewed in place, {} uploaded again ({} bytes), {} in use that S3 had lost uploaded again, {} left to expire, {} failed",
        started.elapsed(),
        counts[0].load(Relaxed),
        refresh_after,
        counts[1].load(Relaxed),
        uploaded_bytes.load(Relaxed),
        lost.load(Relaxed),
        counts[2].load(Relaxed),
        counts[3].load(Relaxed)
    );
}

/// Uploads to S3 the action results only the disk holds (see
/// [`TieredActionCache::backfill`]), counting each in
/// `rbe_action_cache_backfill_total`. A failed listing skips it until the
/// next start.
async fn backfill_action_cache(
    tiered: &TieredActionCache,
    remote: &ObjectActionCache,
    concurrency: usize,
    metrics: &Metrics,
) {
    let progress = BackfillProgress::new("the Action Cache");
    let stored = match remote.stored_hashes().await {
        Ok(stored) => stored,
        Err(e) => {
            warn!(
                "S3 backfill of the Action Cache skipped, the bucket listing failed: {}",
                e
            );
            return;
        }
    };
    info!(
        "S3 backfill of the Action Cache: {} results in S3, listed in {:?}; uploading the ones only the disk holds",
        stored.len(),
        progress.started.elapsed()
    );
    tiered
        .backfill(&stored, concurrency, |outcome, size| {
            metrics.record_action_cache_backfill(progress.record(outcome, size));
        })
        .await;
    progress.finish();
}

fn spawn_cas_stats_collector(backend: Arc<DiskBackend>, metrics: Arc<Metrics>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(CAS_STATS_INTERVAL);
        loop {
            interval.tick().await;
            let size = backend.size_bytes();
            let entries = backend.count_entries().await;
            metrics.record_cas_stats(size, entries);
        }
    });
}

/// Persists the proxy's in-memory download counters every
/// [`DOWNLOAD_FLUSH_INTERVAL`]; serving never pays a disk write for them.
fn spawn_download_flusher(proxy: Arc<PullThroughCache>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(DOWNLOAD_FLUSH_INTERVAL);
        loop {
            interval.tick().await;
            proxy.flush_downloads().await;
        }
    });
}

/// Keepalive, timeout and flow-control settings of the gRPC listener, from
/// the `FERRIS_TCP_KEEPALIVE_SECS`, `FERRIS_HTTP2_*` and `FERRIS_REQUEST_TIMEOUT_SECS`
/// environment.
///
/// The windows are fixed rather than adaptive by default: h2 sheds a
/// connection (`GOAWAY ENHANCE_YOUR_CALM "too_many_data_frames"`) once the
/// small DATA frames it holds unread exceed half the connection window, and
/// the adaptive window starts at 64 KiB. A worker that starts with a full
/// queue sends hundreds of small CAS requests at once and lost every read on
/// its connection to that limit.
struct GrpcTransport {
    tcp_keepalive_secs: u64,
    http2_keepalive_interval_secs: u64,
    http2_keepalive_timeout_secs: u64,
    request_timeout_secs: u64,
    http2_adaptive_window: bool,
    http2_connection_window_bytes: u32,
    http2_stream_window_bytes: u32,
}

impl GrpcTransport {
    fn from_env() -> Self {
        Self {
            tcp_keepalive_secs: parsed_or("FERRIS_TCP_KEEPALIVE_SECS", 60),
            http2_keepalive_interval_secs: parsed_or("FERRIS_HTTP2_KEEPALIVE_INTERVAL_SECS", 60),
            http2_keepalive_timeout_secs: parsed_or("FERRIS_HTTP2_KEEPALIVE_TIMEOUT_SECS", 30),
            request_timeout_secs: parsed_or("FERRIS_REQUEST_TIMEOUT_SECS", 600),
            http2_adaptive_window: rbe_core::env::var("FERRIS_HTTP2_ADAPTIVE_WINDOW")
                .map(|s| s == "true" || s == "1")
                .unwrap_or(false),
            http2_connection_window_bytes: parsed_or(
                "FERRIS_HTTP2_CONNECTION_WINDOW_BYTES",
                16 << 20,
            ),
            http2_stream_window_bytes: parsed_or("FERRIS_HTTP2_STREAM_WINDOW_BYTES", 4 << 20),
        }
    }

    /// A tonic server builder with these settings, serving TLS when both
    /// `FERRIS_TLS_CERT` and `FERRIS_TLS_KEY` hold PEM data and plaintext otherwise.
    fn server_builder(&self) -> Result<Server, Box<dyn std::error::Error>> {
        info!("HTTP/2 Configuration: tcp_keepalive={}s, http2_interval={}s, http2_timeout={}s, request_timeout={}s, adaptive_window={}, connection_window={}, stream_window={}",
              self.tcp_keepalive_secs, self.http2_keepalive_interval_secs, self.http2_keepalive_timeout_secs,
              self.request_timeout_secs, self.http2_adaptive_window,
              self.http2_connection_window_bytes, self.http2_stream_window_bytes);

        let builder = Server::builder()
            .tcp_keepalive(Some(Duration::from_secs(self.tcp_keepalive_secs)))
            .tcp_nodelay(true)
            .http2_keepalive_interval(Some(Duration::from_secs(
                self.http2_keepalive_interval_secs,
            )))
            .http2_keepalive_timeout(Some(Duration::from_secs(self.http2_keepalive_timeout_secs)))
            .http2_adaptive_window(Some(self.http2_adaptive_window))
            .initial_connection_window_size(self.http2_connection_window_bytes)
            .initial_stream_window_size(self.http2_stream_window_bytes)
            .timeout(Duration::from_secs(self.request_timeout_secs));

        let (Ok(cert_pem), Ok(key_pem)) = (
            rbe_core::env::var("FERRIS_TLS_CERT"),
            rbe_core::env::var("FERRIS_TLS_KEY"),
        ) else {
            info!("Running without TLS (plaintext mode)");
            return Ok(builder);
        };
        info!("Configuring TLS with provided certificates");
        let identity = Identity::from_pem(cert_pem.as_bytes(), key_pem.as_bytes());
        let builder = builder
            .tls_config(ServerTlsConfig::new().identity(identity))
            .map_err(|e| format!("Failed to configure TLS: {}", e))?;
        info!("TLS enabled successfully");
        Ok(builder)
    }
}

impl RbeServer {
    /// Opens every store under [`RbeServerConfig::cache_dir`] without
    /// scanning it; loading their state from disk is deferred to [`run`].
    ///
    /// [`run`]: RbeServer::run
    pub async fn new(config: RbeServerConfig) -> Result<Self, Box<dyn std::error::Error>> {
        let metrics = Arc::new(Metrics::new());
        let cas_backend = Arc::new(
            DiskBackend::with_max_size(format!("{}/cas", config.cache_dir), config.cas_max_size_gb)
                .await
                .map_err(|e| format!("Failed to initialize CAS backend: {}", e))?
                .with_small_blob_reserve(
                    config.cas_large_blob_bytes,
                    config.cas_small_reserve_gb << 30,
                ),
        );
        let action_cache = Arc::new(
            DiskActionCache::new(
                format!("{}/ac", config.cache_dir),
                config.ac_max_size_gb,
                Duration::from_secs(config.ac_ttl_secs),
                config.l1_cache_capacity,
                Duration::from_secs(config.l1_cache_ttl_secs),
            )
            .await
            .map_err(|e| format!("Failed to initialize ActionCache backend: {}", e))?,
        );
        let mut cas: SharedCasBackend = cas_backend.clone();
        let mut cas_tiers = None;
        let mut action_cache_tiers = None;
        let mut action_cache_store: Arc<dyn ActionCacheStore> = action_cache.clone();
        if let Some(bucket) = &config.cas_s3_bucket {
            let remote = ObjectStoreBackend::s3_from_env(bucket, config.cas_s3_prefix.clone())
                .map_err(|e| format!("Failed to initialize the S3 CAS tier: {}", e))?;
            remote
                .check_access()
                .await
                .map_err(|e| format!("S3 CAS tier s3://{bucket} is not usable: {}", e))?;
            info!(
                "CAS and ActionCache tiers: s3://{}/{}{{cas,ac}}/",
                bucket, config.cas_s3_prefix
            );
            let remote_action_cache = Arc::new(remote.action_cache());
            let mut tiered_action_cache =
                TieredActionCache::new(action_cache.clone(), remote_action_cache.clone());
            if let Some(after) = config.cas_s3_refresh_after {
                tiered_action_cache = tiered_action_cache.with_renewal(after);
            }
            let tiered_action_cache = Arc::new(tiered_action_cache);
            action_cache_store = tiered_action_cache.clone();
            action_cache_tiers = Some((tiered_action_cache, remote_action_cache));
            let remote = Arc::new(remote);
            let mut tiered_backend = TieredBackend::new(cas_backend.clone(), remote.clone())
                .with_metrics(metrics.clone());
            if let Some(after) = config.cas_s3_refresh_after {
                tiered_backend = tiered_backend.with_remote_renewal(after);
            }
            let tiered = Arc::new(tiered_backend);
            cas = tiered.clone();
            cas_tiers = Some((tiered, remote));
        }
        info!(
            "Cache opened at {} (cas_max_gb={} cas_small_reserve_gb={} ac_max_gb={} ac_ttl_secs={})",
            config.cache_dir,
            config.cas_max_size_gb,
            config.cas_small_reserve_gb,
            config.ac_max_size_gb,
            config.ac_ttl_secs
        );

        let mut proxy_config = ProxyConfig::from_env();
        if rbe_core::env::var(rbe_proxy::config::ENV_DIR).is_err() {
            proxy_config.dir = PathBuf::from(&config.cache_dir).join("proxy");
        }
        let proxy_cache = PullThroughCache::new(proxy_config, metrics.clone())
            .await
            .map_err(|e| format!("Failed to initialize pull-through cache: {}", e))?;

        let scheduler =
            Arc::new(MultiLevelScheduler::new().with_tenant_caps(config.tenant_caps.clone()));
        let state_manager = Arc::new(StateMachineManager::new());
        let worker_registry = Arc::new(WorkerRegistry::new());
        let results_store = Arc::new(ResultsStore::new());
        let action_cache_log = Arc::new(ActionCacheLog::new());

        let (role_control, role, elector) =
            match ElectionConfig::from_env().map_err(|e| format!("Leader election: {e}"))? {
                Some(election) => {
                    info!(
                        "Leader election on lease {}/{} as {}",
                        election.namespace, election.lease, election.identity
                    );
                    let (control, role) = Role::new(false);
                    let elector = Elector::new(election, &config.cache_dir)
                        .map_err(|e| format!("Leader election client: {e}"))?;
                    (control, role, Some(Arc::new(elector)))
                }
                None => {
                    let (control, role) = Role::new(true);
                    (control, role, None)
                }
            };

        let recorder =
            execution_service::ActionRecorder::new(action_cache_store.clone(), cas.clone())
                .with_metrics(metrics.clone())
                .with_action_cache_log(action_cache_log.clone());
        let execution_engine = ExecutionEngine::new(
            scheduler.clone(),
            worker_registry.clone(),
            state_manager.clone(),
            results_store.clone(),
            Arc::new(recorder),
        )
        .with_metrics(metrics.clone());
        let execution_engine = Arc::new(match &elector {
            Some(_) => execution_engine
                .with_adoption_window(role.watch_leader(), config.execution_adoption_window),
            None => execution_engine,
        });

        let mut bes_config = BesConfig::from_env();
        if rbe_core::env::var("FERRIS_BES_DATA_DIR").is_err() {
            bes_config.data_dir = PathBuf::from(&config.cache_dir).join("bes");
        }
        let live_bus = LiveBus::new();
        let mut bes_storage = BesStorage::new(bes_config.clone())
            .await?
            .with_action_cache_log(action_cache_log.clone())
            .with_live_bus(live_bus.clone())
            .with_metrics(metrics.clone())
            .with_role(role.clone());
        info!("BES storage opened at {:?}", bes_config.data_dir);

        let mut durable_bes = None;
        if let Some((_, remote)) = cas_tiers.as_ref().filter(|_| config.bes_journal) {
            let (evicted_tx, evicted) = tokio::sync::mpsc::unbounded_channel();
            bes_storage = bes_storage.with_annex_export().with_evicted(evicted_tx);
            let archive = Arc::new(Archive::new(
                remote.store(),
                remote.prefix(),
                bes_config.clone(),
            ));
            let writer = std::env::var("POD_NAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .unwrap_or_else(|_| "ferris".to_string());
            let journal = Arc::new(Journal::new(
                remote.store(),
                remote.prefix(),
                &writer,
                bes_storage.clone(),
                archive.clone(),
            ));
            info!(
                "BES journal and archive: s3://{}/{}bes/{{log,archive}}/",
                config.cas_s3_bucket.as_deref().unwrap_or_default(),
                remote.prefix()
            );
            durable_bes = Some(DurableBes {
                journal,
                archive,
                evicted,
            });
        }

        Ok(Self {
            config,
            cas_backend,
            cas,
            cas_tiers,
            action_cache_tiers,
            action_cache,
            action_cache_store,
            action_cache_log,
            proxy_cache,
            metrics,
            scheduler,
            state_manager,
            worker_registry,
            results_store,
            execution_engine,
            bes_config,
            bes_storage,
            live_bus,
            role,
            role_control: Arc::new(role_control),
            elector,
            durable_bes,
        })
    }

    /// Serves until `SIGTERM` or Ctrl-C.
    ///
    /// On the signal both listeners stop accepting and in-flight requests get
    /// up to [`SHUTDOWN_DRAIN_SECS`] to finish; pending proxy download counts
    /// are then flushed. A listener that stops on its own is an error and
    /// ends the process rather than leaving the other port serving alone.
    pub async fn run(mut self) -> Result<(), Box<dyn std::error::Error>> {
        let addr: SocketAddr =
            format!("{}:{}", self.config.bind_address, self.config.port).parse()?;

        info!(
            "FerrisRBE listening on {} (CAS, ActionCache, Remote Asset, Execution, WorkerService, BES); embedded_ui={}",
            addr,
            self.config.ui_assets.is_some()
        );

        self.execution_engine.clone().spawn();
        info!("ExecutionEngine started");

        let metrics = self.metrics.clone();
        metrics.clone().spawn_process_collector();
        spawn_cas_stats_collector(self.cas_backend.clone(), metrics.clone());
        spawn_execution_load_collector(
            self.scheduler.clone(),
            self.worker_registry.clone(),
            metrics.clone(),
        );
        spot::spawn_from_env(self.role.clone(), metrics.clone());
        match autoscale::AutoscaleConfig::from_env() {
            Ok(None) => {}
            Ok(Some(config)) => match autoscale::KubeFleet::new(&config) {
                Ok(fleet) => {
                    nodes::spawn_from_env(&config, self.role.clone(), self.metrics.clone());
                    tokio::spawn(autoscale::run(
                        config,
                        fleet,
                        self.role.clone(),
                        self.scheduler.clone(),
                        self.worker_registry.clone(),
                        metrics.clone(),
                    ));
                }
                Err(e) => error!("autoscaler disabled: no Kubernetes API: {e:#}"),
            },
            Err(e) => error!("autoscaler disabled: {e:#}"),
        }

        let readiness = Arc::new(Readiness::new());
        let durable_bes = self.durable_bes.take();
        let journal = durable_bes.as_ref().map(|d| d.journal.clone());
        self.spawn_warm_ups(readiness.clone(), durable_bes.as_ref());
        if let Some(durable) = durable_bes {
            spawn_archiver(durable, self.role.clone());
        }
        spawn_leader_gauge(self.role.clone(), metrics.clone());
        if let Some(elector) = &self.elector {
            tokio::spawn(
                elector
                    .clone()
                    .run(self.role_control.clone(), readiness.clone()),
            );
        }

        if self.proxy_cache.config().enabled {
            spawn_download_flusher(self.proxy_cache.clone());
        }

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let elector = self.elector.clone();
        let control = self.role_control.clone();
        let scheduler = self.scheduler.clone();
        let registry = self.worker_registry.clone();
        let execution_drain = self.config.execution_drain;
        tokio::spawn(async move {
            let handed_over = async {
                match &elector {
                    Some(elector) => elector.handed_over().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = shutdown_signal() => info!("Shutdown signal received"),
                _ = handed_over => info!("Shutting down to hand over the lease"),
            }
            if let Some(elector) = &elector {
                elector.release().await;
            }
            control.set_leader(false);
            control.drain();
            drain_executions(&scheduler, &registry, execution_drain).await;
            control.close();
            info!("Long-lived streams closed; draining connections");
            let _ = shutdown_tx.send(true);
        });

        let critical_actions = critical_actions::CriticalActions::from_env()?;
        if !critical_actions.is_empty() {
            info!("Critical actions: {:?}", critical_actions);
        }
        let cas = self.cas.clone();
        let action_cache_store = self.action_cache_store.clone();
        let byte_stream_service = byte_stream::ByteStreamService::new(cas.clone(), metrics.clone());
        let result_verifier = Arc::new(action_cache_service::ResultVerifier::new(cas.clone()));
        let action_cache_service = action_cache_service::ActionCacheService::with_verifier(
            action_cache_store.clone(),
            result_verifier.clone(),
            metrics.clone(),
        )
        .with_log(self.action_cache_log.clone());
        let cas_service = cas_service::CasService::new(cas.clone(), metrics.clone());
        let execution_service = execution_service::ExecutionService::new(
            self.scheduler.clone(),
            self.state_manager.clone(),
            action_cache_store,
            self.results_store.clone(),
            cas.clone(),
        )
        .with_critical_actions(critical_actions)
        .with_verifier(result_verifier)
        .with_metrics(metrics.clone())
        .with_action_cache_log(self.action_cache_log.clone())
        .with_role(self.role.clone());
        let capabilities_service =
            capabilities_service::CapabilitiesService::new(true, metrics.clone());
        let worker_service = worker_service::WorkerServiceImpl::new(
            self.worker_registry.clone(),
            self.execution_engine.clone(),
        )
        .with_role(self.role.clone());
        let mut remote_asset_service = remote_asset_service::RemoteAssetService::new(
            self.proxy_cache.clone(),
            self.cas_backend.clone(),
            metrics.clone(),
        );
        if let Some((tiered, _)) = &self.cas_tiers {
            remote_asset_service = remote_asset_service.with_remote_tier(tiered.clone());
        }

        let auth_state = Arc::new(auth::AuthState::from_env());
        let auth_config = auth_state.config();
        info!(
            "Auth: http={} grpc={} issuer={} allowed_clients={:?} required_role={:?} required_group={:?}",
            if auth_config.enabled {
                "enforced"
            } else {
                "open"
            },
            if auth_config.grpc_enabled {
                "enforced"
            } else {
                "open"
            },
            auth_config.issuer.as_deref().unwrap_or("none"),
            auth_config.allowed_clients,
            auth_config.required_role,
            auth_config.required_group
        );
        if auth_config.grpc_enabled && auth_config.worker_tokens.is_empty() {
            warn!(
                "gRPC auth is enforced but FERRIS_AUTH_WORKER_TOKENS is empty: no worker can connect"
            );
        }
        let transport = GrpcTransport::from_env();
        let incoming = ClosingIncoming::new(
            TcpIncoming::new(
                addr,
                true,
                Some(Duration::from_secs(transport.tcp_keepalive_secs)),
            )
            .map_err(|e| format!("Failed to bind {addr}: {e}"))?,
            shutdown_rx.clone(),
        );
        let mut server_builder = transport
            .server_builder()?
            .layer(auth::GrpcAuthLayer::new(auth_state.clone()));

        let mut bes_service =
            BesService::new(self.bes_storage.clone()).with_role(self.role.clone());
        if let Some(journal) = journal {
            bes_service = bes_service.with_journal(journal, self.config.bes_journal_flush);
        }
        let grpc = server_builder
            .add_service(byte_stream_service.into_service())
            .add_service(action_cache_service.into_service())
            .add_service(cas_service.into_service())
            .add_service(execution_service.into_service())
            .add_service(capabilities_service.into_service())
            .add_service(worker_service.into_service())
            .add_service(remote_asset_service.into_service())
            .add_service(bes_service.into_service())
            .serve_with_incoming_shutdown(incoming, stop_when(shutdown_rx.clone()));

        let http_addr: SocketAddr =
            format!("{}:{}", self.config.bind_address, self.config.http_port).parse()?;
        let proxy_state = Arc::new(ProxyState {
            cache: self.proxy_cache.clone(),
            metrics: metrics.clone(),
        });
        self.live_bus.watch_workers(self.worker_registry.clone());
        let warm_leases =
            Arc::new(rbe_bes::lease::WarmLeases::default().with_metrics(self.metrics.clone()));
        let edition = edition::Edition::from_env()?;
        info!("edition: {}", edition.name());
        match edition.warm_images("producer jobs", snapshot::SnapshotConfig::from_env()) {
            Ok(None) => {}
            Ok(Some(config)) => match Kube::in_cluster() {
                Ok(kube) => {
                    nodes::spawn_for_jobs(&config, self.role.clone(), self.metrics.clone());
                    warm_leases.await_restore();
                    tokio::spawn(snapshot::run(
                        config,
                        kube,
                        self.role.clone(),
                        self.bes_storage.clone(),
                        warm_leases.clone(),
                        snapshot::ImageStore {
                            action_cache: self.action_cache_store.clone(),
                            remote: self
                                .action_cache_tiers
                                .as_ref()
                                .map(|(_, remote)| remote.clone()),
                            cas: self.cas.clone(),
                            metrics: self.metrics.clone(),
                            renewal: self
                                .cas_tiers
                                .as_ref()
                                .zip(self.config.cas_s3_refresh_after)
                                .map(|((_, s3), after)| snapshot::ImageRenewal {
                                    s3: s3.clone(),
                                    after,
                                    every: self.config.cas_s3_refresh_every,
                                }),
                        },
                    ));
                }
                Err(e) => error!("producer jobs disabled: no Kubernetes API: {e:#}"),
            },
            Err(e) => error!("producer jobs disabled: {e:#}"),
        }
        match edition.warm_images("prefetch jobs", prefetch::PrefetchConfig::from_env()) {
            Ok(None) => {}
            Ok(Some(config)) => match Kube::in_cluster() {
                Ok(kube) => {
                    tokio::spawn(prefetch::run(
                        config,
                        kube,
                        self.role.clone(),
                        self.bes_storage.clone(),
                        warm_leases.clone(),
                    ));
                }
                Err(e) => error!("prefetch jobs disabled: no Kubernetes API: {e:#}"),
            },
            Err(e) => error!("prefetch jobs disabled: {e:#}"),
        }
        let sandboxes = match sandbox::SandboxConfig::from_env() {
            Ok(None) => None,
            Ok(Some(config)) => match Kube::in_cluster() {
                Ok(kube) => {
                    let sandboxes = Arc::new(sandbox::Sandboxes::new(config, kube));
                    tokio::spawn(sandbox::reap(sandboxes.clone(), self.role.clone()));
                    Some(sandboxes)
                }
                Err(e) => {
                    error!("sandboxes disabled: no Kubernetes API: {e:#}");
                    None
                }
            },
            Err(e) => {
                error!("sandboxes disabled: {e:#}");
                None
            }
        };
        let mut bes_api = BesApi::new(self.bes_storage.clone(), self.bes_config.clone())
            .with_leases(warm_leases)
            .with_cas(cas.clone())
            .with_workers(self.worker_registry.clone())
            .with_proxy(self.proxy_cache.clone());
        if let Some((_, remote)) = &self.cas_tiers {
            bes_api = bes_api.with_blob_store(remote.clone());
        }
        if let Some(sandboxes) = sandboxes {
            bes_api = bes_api.with_sandboxes(sandboxes);
        }
        let mut http = probes::router(metrics.clone(), readiness)
            .merge(rbe_proxy::router(proxy_state))
            .merge(bes_api.router())
            .merge(rbe_bes::live::router(
                self.live_bus.clone(),
                self.worker_registry.clone(),
                self.bes_storage.clone(),
            ))
            .merge(rbe_mcp::router(
                self.bes_storage.clone(),
                Some(cas.clone()),
                Some(self.worker_registry.clone()),
                Some(self.proxy_cache.clone()),
                metrics.clone(),
            ));
        if let Some(assets) = self.config.ui_assets {
            http = with_embedded_ui(http, assets);
        }
        http = http
            .layer(axum::middleware::from_fn_with_state(
                auth_state,
                auth::auth_middleware,
            ))
            .layer(TimeoutLayer::with_status_code(
                axum::http::StatusCode::REQUEST_TIMEOUT,
                Duration::from_secs(HTTP_REQUEST_TIMEOUT_SECS),
            ))
            .layer(CatchPanicLayer::new());
        let listener = tokio::net::TcpListener::bind(http_addr).await?;
        info!(
            "HTTP server listening on http://{} (BES API, UI, proxy, metrics, probes)",
            http_addr
        );
        let http_server =
            axum::serve(listener, http).with_graceful_shutdown(stop_when(shutdown_rx.clone()));

        let mut grpc_task = tokio::spawn(grpc);
        let mut http_task = tokio::spawn(http_server.into_future());
        tokio::select! {
            result = &mut grpc_task => {
                exited("gRPC", join_outcome(result), &shutdown_rx)?;
                drain("HTTP", http_task).await;
            }
            result = &mut http_task => {
                exited("HTTP", join_outcome(result), &shutdown_rx)?;
                drain("gRPC", grpc_task).await;
            }
        }
        self.proxy_cache.flush_downloads().await;
        info!("FerrisRBE stopped");
        Ok(())
    }

    /// Loads the in-memory state of every store from the PVC while the
    /// listeners already serve.
    ///
    /// BES and the proxy hold a readiness gate until their load completes;
    /// BES maintenance (sweeps and retention) starts only once BES has loaded.
    /// The CAS and the action cache load in the background without a gate:
    /// with S3 behind them a miss on the half-indexed disk is served by read
    /// through, so the only cost of taking traffic early is more S3 reads and
    /// no local eviction until the index is complete. A load that fails is
    /// [`fatal`]: the pod restarts instead of serving a partial cache.
    fn spawn_warm_ups(&self, readiness: Arc<Readiness>, durable_bes: Option<&DurableBes>) {
        readiness.gate("bes");
        if self.proxy_cache.config().enabled {
            readiness.gate("proxy");
        }

        let cas = self.cas_backend.clone();
        let refresh = self.cas_tiers.clone().zip(self.config.cas_s3_refresh_after);
        let refresh_every = self.config.cas_s3_refresh_every;
        let backfill_from_disk =
            self.config.cas_s3_backfill && self.config.cas_s3_backfill_concurrency > 0;
        let backfill = self.cas_tiers.clone().filter(|_| backfill_from_disk);
        let concurrency = self.config.cas_s3_backfill_concurrency;
        let metrics = self.metrics.clone();
        tokio::spawn(async move {
            if let Err(e) = cas.warm_up().await {
                fatal("CAS warm-up failed", &e);
            }
            if let Some((tiered, remote)) = backfill {
                backfill_cas(&tiered, &remote, concurrency, &metrics).await;
            }
            if let Some(((tiered, remote), refresh_after)) = refresh {
                let mut every = tokio::time::interval(refresh_every);
                every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    every.tick().await;
                    refresh_cas(&tiered, &remote, refresh_after, concurrency, &metrics).await;
                }
            }
        });

        let action_cache = self.action_cache.clone();
        let backfill = self
            .action_cache_tiers
            .clone()
            .filter(|_| backfill_from_disk);
        let metrics = self.metrics.clone();
        tokio::spawn(async move {
            if let Err(e) = action_cache.warm_up().await {
                fatal("ActionCache warm-up failed", &e);
            }
            if let Some((tiered, remote)) = backfill {
                backfill_action_cache(&tiered, &remote, concurrency, &metrics).await;
            }
        });

        let bes = self.bes_storage.clone();
        let gates = readiness.clone();
        let durable = durable_bes.map(|d| (d.journal.clone(), d.archive.clone()));
        let follow_every = self.config.bes_journal_follow;
        let archive_sync_every = self.config.bes_archive_sync;
        let concurrency = self.config.cas_s3_backfill_concurrency.max(1);
        let role = self.role.clone();
        tokio::spawn(async move {
            let mut bootstrapped = false;
            if let Some((_, archive)) = &durable {
                match archive.bootstrap(concurrency).await {
                    Ok(0) => {}
                    Ok(_) => {
                        bootstrapped = true;
                        bes.reindex_labels();
                    }
                    Err(e) => fatal("BES bootstrap from the archive failed", &e),
                }
            }
            let history = {
                let bes = bes.clone();
                tokio::spawn(async move {
                    if let Err(e) = bes.warm_up().await {
                        fatal("BES warm-up failed", &e);
                    }
                })
            };
            if let Some((journal, _)) = &durable {
                journal.resume(bootstrapped).await;
                if let Err(e) = journal.catch_up().await {
                    warn!("BES journal: first follow round failed: {}", e);
                }
                journal.clone().spawn_follower(follow_every);
                spawn_archive_sync(journal.clone(), archive_sync_every);
            }
            gates.clear("bes");
            bes.spawn_live_counters();
            history.await.ok();
            bes.spawn_maintenance(role);
            if let Some((_, archive)) = durable {
                if let Err(e) = archive.backfill(&bes, 4).await {
                    warn!("BES archive backfill failed: {}", e);
                }
            }
        });

        if self.proxy_cache.config().enabled {
            let proxy = self.proxy_cache.clone();
            let gates = readiness.clone();
            tokio::spawn(async move {
                match proxy.warm_up().await {
                    Ok(()) => gates.clear("proxy"),
                    Err(e) => fatal("Pull-through cache warm-up failed", &e),
                }
            });
        }
    }
}

/// Archives every build the storage writes out while this replica leads,
/// then marks it archived in the journal.
fn spawn_archiver(durable: DurableBes, role: Role) {
    let DurableBes {
        journal,
        archive,
        mut evicted,
    } = durable;
    tokio::spawn(async move {
        while let Some(invocation_id) = evicted.recv().await {
            if !role.is_leader() {
                continue;
            }
            match archive.upload(&invocation_id).await {
                Ok(bytes) => {
                    if let Err(e) = journal.write_archived(&invocation_id).await {
                        warn!("BES archive: marking {} failed: {}", invocation_id, e);
                    }
                    info!("BES archive: {} uploaded ({} bytes)", invocation_id, bytes);
                }
                Err(e) => warn!("BES archive: uploading {} failed: {}", invocation_id, e),
            }
        }
    });
}

/// Imports the archived builds this replica lacks, now and every `every`.
fn spawn_archive_sync(journal: Arc<Journal>, every: Duration) {
    tokio::spawn(async move {
        let mut sync = rbe_bes::journal::ArchiveSync::default();
        loop {
            if let Err(e) = journal.sync_archive(&mut sync).await {
                warn!("BES archive sync failed: {}", e);
            }
            tokio::time::sleep(every).await;
        }
    });
}

/// Keeps `rbe_leader` in step with the role.
fn spawn_leader_gauge(role: Role, metrics: Arc<Metrics>) {
    let mut leader = role.watch_leader();
    tokio::spawn(async move {
        loop {
            let leads = *leader.borrow_and_update();
            metrics.record_leader(leads);
            if leader.changed().await.is_err() {
                return;
            }
        }
    });
}

/// Waits until no execution is queued or running, or `deadline` passes.
async fn drain_executions(
    scheduler: &MultiLevelScheduler,
    registry: &WorkerRegistry,
    deadline: Duration,
) {
    let started = std::time::Instant::now();
    loop {
        let queued = scheduler.queued_len();
        let running = registry.load().running;
        if queued == 0 && running == 0 {
            info!("Executions drained in {:?}", started.elapsed());
            return;
        }
        if started.elapsed() >= deadline {
            warn!(
                "{} running and {} queued executions left after {:?}; Bazel resubmits them to the next leader",
                running, queued, deadline
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// The gRPC listener, closed the moment shutdown starts. tonic stops
/// accepting then, but keeps the socket open until every connection has
/// drained; a client that connects meanwhile (the leader Service still lists
/// this pod for a moment) would sit in the backlog until its connect timeout
/// instead of being refused and retrying against the next leader.
struct ClosingIncoming(Arc<parking_lot::Mutex<Option<TcpIncoming>>>);

impl ClosingIncoming {
    fn new(incoming: TcpIncoming, shutdown: watch::Receiver<bool>) -> Self {
        let slot = Arc::new(parking_lot::Mutex::new(Some(incoming)));
        let closer = slot.clone();
        tokio::spawn(async move {
            stop_when(shutdown).await;
            closer.lock().take();
        });
        Self(slot)
    }
}

impl tokio_stream::Stream for ClosingIncoming {
    type Item = std::io::Result<tokio::net::TcpStream>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        match self.0.lock().as_mut() {
            Some(incoming) => std::pin::Pin::new(incoming).poll_next(cx),
            None => std::task::Poll::Ready(None),
        }
    }
}

/// Logs `error` and exits with status 1.
fn fatal(what: &str, error: &dyn std::fmt::Display) -> ! {
    error!("{}: {}", what, error);
    std::process::exit(1)
}

/// Resolves once the shutdown flag is raised.
async fn stop_when(mut shutdown: watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stop| *stop).await;
}

/// Resolves on `SIGTERM` from the kubelet or Ctrl-C at a terminal.
///
/// The binary runs as PID 1 in its container, and the kernel applies no
/// default action to signals sent to PID 1: without this handler `SIGTERM`
/// is ignored until the grace period expires and the pod is killed.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(e) => {
                warn!("SIGTERM handler not installed: {}", e);
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

/// Flattens a listener task's join result into a single error message.
fn join_outcome<E: std::fmt::Display>(
    result: Result<Result<(), E>, tokio::task::JoinError>,
) -> Result<(), String> {
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// A listener that stops without a shutdown signal (bind failure, panic)
/// takes the process down rather than leaving the other port serving alone.
fn exited(
    name: &str,
    outcome: Result<(), String>,
    shutdown: &watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error>> {
    outcome.map_err(|e| format!("{name} server failed: {e}"))?;
    if !*shutdown.borrow() {
        return Err(format!("{name} server exited without a shutdown signal").into());
    }
    Ok(())
}

/// Waits up to [`SHUTDOWN_DRAIN_SECS`] for a listener to finish its
/// in-flight requests; past that the process exits without it.
async fn drain<E: std::fmt::Display>(name: &str, task: JoinHandle<Result<(), E>>) {
    match tokio::time::timeout(Duration::from_secs(SHUTDOWN_DRAIN_SECS), task).await {
        Ok(result) => {
            if let Err(e) = join_outcome(result) {
                warn!("{} server ended with an error during drain: {}", name, e);
            }
        }
        Err(_) => warn!(
            "{} server still draining after {}s; exiting anyway",
            name, SHUTDOWN_DRAIN_SECS
        ),
    }
}
