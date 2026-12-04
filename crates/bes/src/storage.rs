//! BES event storage and summary derivation.
//!
//! Memory is bounded by what is live: builds still streaming events, one
//! listing entry per retained build and one aggregate per known target or
//! test label. Everything per build (events, console, targets) lives on disk
//! under `<data_dir>/<invocation_id>/` and is read on demand.
//!
//! Several BEP fields read here, such as `ActionExecuted.label`, are marked
//! deprecated in the protocol yet remain the only source of that data in the
//! events Bazel emits, hence the module-wide `allow(deprecated)`.
#![allow(deprecated)]

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use prost::Message;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tracing::{debug, info, warn};

use crate::config::BesConfig;
use crate::console::Console;
use crate::live::{LiveBus, LiveEvent};
use crate::models::{
    is_failed_probe, BuildInputs, BuildListItem, BuildPage, BuildStatus, BuildSummary, GlobalStats,
    MnemonicTimeline, Page, TargetActionMetrics, TargetCacheMiss, TargetExecution,
    TargetExecutionStatus, TargetSummary as TargetSummaryModel, TestExecution,
    TestSummary as TestSummaryModel,
};
use crate::profile::BuildProfile;
pub use rbe_core::page::MAX_PAGE_SIZE;
use rbe_core::role::Role;
use rbe_core::tenant::Tenant;
use rbe_metrics::Metrics;
use rbe_proto::build::bazel::build_event_stream::build_event::Payload;
use rbe_proto::build::bazel::build_event_stream::{
    build_event_id, ActionExecuted, BuildEvent, BuildEventId, BuildFinished, BuildMetrics,
    BuildStarted, BuildToolLogs, TargetComplete, TestResult, TestStatus,
};
use rbe_proto::tools::protos::SpawnExec;
use rbe_storage::cache::action_cache_log::{ActionCacheLog, TargetCacheStats, WorkerPlacements};
use std::collections::BTreeMap;
use tokio::task::JoinError;

/// Page size of the paginated listings when the caller gives none.
pub const DEFAULT_PAGE_SIZE: usize = 50;

/// A finalized invocation stays in memory this long so the trailing events
/// Bazel sends after `BuildFinished` (tool logs, `last_message`) find it.
const FINALIZED_GRACE: Duration = Duration::from_secs(300);
/// An invocation without events for this long is persisted and evicted.
const IDLE_EVICTION: Duration = Duration::from_secs(12 * 3600);
/// How long an empty build directory is left alone before the index drops
/// it, so one created by a stream that is about to write is kept.
const EMPTY_DIR_GRACE: Duration = Duration::from_secs(3600);
/// How long the event log of an in-progress build that is not in memory
/// stays unchanged before the build counts as interrupted; past Bazel's
/// retries of a stream cut by a server restart.
const ORPHAN_GRACE: Duration = Duration::from_secs(3600);
/// How often the action counts of running builds are refreshed.
const LIVE_COUNTERS_INTERVAL: Duration = Duration::from_secs(2);
/// Largest `BuildToolLogs` text kept inline in the event log.
const MAX_INLINE_TOOL_LOG: usize = 64 * 1024;
/// Period of the eviction sweep.
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// How long a build whose stream ended without `BuildFinished` waits for
/// Bazel to reconnect before it counts as interrupted; `build:ci` retries
/// the upload for about 30 s.
const STREAM_RESUME_GRACE: Duration = Duration::from_secs(120);
/// Period of the check for builds whose stream ended without a finish.
const ABANDONED_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// Share of `max_size_bytes` a size eviction brings the store down to, so the
/// next builds do not trigger another one at once.
const SIZE_CAP_TARGET_PERCENT: u64 = 90;

/// `build_event_stream.TestStatus` value that [`is_important_event`] omits:
/// `PASSED`, like the successful actions and targets it leaves out.
const OMITTED_TEST_STATUS: i64 = 1;

/// Failure of a BES storage operation.
#[derive(Debug, thiserror::Error)]
pub enum BesError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Invocation not found: {0}")]
    InvocationNotFound(String),
}

/// Result of a BES storage operation.
pub type Result<T> = std::result::Result<T, BesError>;

/// In-memory state of an invocation that is still streaming or within its
/// finalization grace.
#[derive(Debug, Clone)]
struct InvocationState {
    summary: BuildSummary,
    /// Labels already listed in `summary.targets`.
    known_targets: HashSet<String>,
    /// Action totals per target label, joined into its execution record.
    action_metrics: HashMap<String, TargetActionMetrics>,
    /// The summary, console and target executions have been persisted.
    indexed: bool,
    /// When the build finished; starts the [`FINALIZED_GRACE`].
    finalized_at: Option<Instant>,
    last_event_at: Instant,
    /// Rule kind per target label, from `TargetConfigured`.
    target_kinds: HashMap<String, String>,
    console: Console,
    /// `BuildMetrics` arrived: its action counts are final and the live
    /// ones from the ActionCache no longer apply.
    has_metrics: bool,
    /// The last stream feeding the build ended without finishing it.
    stream_ended_at: Option<Instant>,
    /// When Bazel sent the latest event. Unlike `last_event_at` it survives
    /// a replay from the journal, which applies old events now.
    last_event_time: Option<DateTime<Utc>>,
}

impl InvocationState {
    fn new(invocation_id: &str) -> Self {
        Self {
            summary: BuildSummary {
                invocation_id: invocation_id.to_string(),
                ..Default::default()
            },
            known_targets: HashSet::new(),
            action_metrics: HashMap::new(),
            indexed: false,
            finalized_at: None,
            last_event_at: Instant::now(),
            target_kinds: HashMap::new(),
            console: Console::default(),
            has_metrics: false,
            stream_ended_at: None,
            last_event_time: None,
        }
    }
}

/// Per-label aggregates being rebuilt away from the served ones.
#[derive(Default)]
struct Aggregates {
    targets: HashMap<String, TargetAggregate>,
    tests: HashMap<String, TestAggregate>,
}

/// Replaces `path` through a hidden sibling, so a reader sees the old file or
/// the whole new one: `summary.json` is read by the index load, the archive
/// upload and the journal while builds finish. Hidden, because both the
/// archive and the empty-directory sweep skip dotfiles; random, because two
/// writers of one summary can race.
async fn write_atomically(path: &Path, data: impl AsRef<[u8]>) -> Result<()> {
    let tmp = temporary_sibling(path);
    let written = async {
        fs::write(&tmp, data).await?;
        fs::rename(&tmp, path).await
    }
    .await;
    if written.is_err() {
        fs::remove_file(&tmp).await.ok();
    }
    Ok(written?)
}

/// A random dotfile next to `path`, to write before renaming over it.
fn temporary_sibling(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!(".{name}.{:016x}.tmp", fastrand::u64(..)))
}

/// Length of `path` in bytes; a missing file is empty.
async fn file_len(path: &Path) -> u64 {
    fs::metadata(path).await.map_or(0, |m| m.len())
}

/// Running totals of one target label across builds.
#[derive(Debug, Clone, Default)]
struct TargetAggregate {
    kind: String,
    latest_status: Option<TargetExecutionStatus>,
    latest_start: Option<String>,
    total: usize,
    success: usize,
    failure: usize,
    cached: usize,
    action_count: u64,
    cached_actions: u64,
    failed_actions: u64,
    timed: u64,
    total_action_ms: u64,
    max_action_ms: u64,
    tags: Vec<String>,
}

impl TargetAggregate {
    fn add(&mut self, ex: &TargetExecution) {
        self.total += 1;
        match ex.status {
            TargetExecutionStatus::Success => self.success += 1,
            TargetExecutionStatus::Failure => self.failure += 1,
            TargetExecutionStatus::Cached => self.cached += 1,
            TargetExecutionStatus::Dependency => {}
        }
        self.action_count += ex.action_count;
        self.cached_actions += ex.cached_actions;
        self.failed_actions += ex.failed_actions;
        if ex.action_duration_ms > 0 && !replayed_action_time(ex) {
            self.timed += 1;
            self.total_action_ms += ex.action_duration_ms;
            self.max_action_ms = self.max_action_ms.max(ex.action_duration_ms);
        }
        if self.kind.is_empty() && !ex.target_kind.is_empty() {
            self.kind = ex.target_kind.clone();
        }
        for tag in &ex.tags {
            if !self.tags.contains(tag) {
                self.tags.push(tag.clone());
            }
        }
        if self.latest_start.as_deref() <= ex.build_start_time.as_deref() {
            self.latest_start = ex.build_start_time.clone();
            self.latest_status = Some(ex.status);
        }
    }

    fn summary(&self, key: &str) -> TargetSummaryModel {
        let (tenant, label) = split_stat_key(key);
        TargetSummaryModel {
            label: label.to_string(),
            tenant: tenant.to_string(),
            target_kind: self.kind.clone(),
            latest_status: self.latest_status.unwrap_or(TargetExecutionStatus::Success),
            total_executions: self.total,
            success_count: self.success,
            failure_count: self.failure,
            cached_count: self.cached,
            action_count: self.action_count,
            cached_actions: self.cached_actions,
            failed_actions: self.failed_actions,
            total_action_ms: self.total_action_ms,
            max_action_ms: self.max_action_ms,
            mean_action_ms: self.total_action_ms.checked_div(self.timed).unwrap_or(0),
            tags: self.tags.clone(),
        }
    }
}

/// Whether `ex` is a record from before [`action_duration_ms`] that counted
/// the replayed times of a cached test: one target's actions outlasting the
/// whole build.
fn replayed_action_time(ex: &TargetExecution) -> bool {
    ex.build_duration_ms > 0 && ex.action_duration_ms > ex.build_duration_ms
}

/// Running totals of one test label across builds.
#[derive(Debug, Clone, Default)]
struct TestAggregate {
    latest_status: Option<String>,
    latest_start: Option<String>,
    total: usize,
    passed: usize,
    failed: usize,
    cached: usize,
    flaky: usize,
    no_status: usize,
}

impl TestAggregate {
    fn add(&mut self, ex: &TestExecution) {
        self.total += 1;
        match ex.status.as_str() {
            "PASSED" => self.passed += 1,
            "FLAKY" => self.flaky += 1,
            "FAILED"
            | "TIMEOUT"
            | "INCOMPLETE"
            | "REMOTE_FAILURE"
            | "FAILED_TO_BUILD"
            | "TOOL_HALTED_BEFORE_TESTING" => self.failed += 1,
            "" | "NO_STATUS" => self.no_status += 1,
            _ => {}
        }
        if ex.cached_locally || ex.cached_remotely {
            self.cached += 1;
        }
        if self.latest_start.as_deref() <= ex.start_time.as_deref() {
            self.latest_start = ex.start_time.clone();
            self.latest_status = Some(ex.status.clone());
        }
    }

    fn summary(&self, key: &str) -> TestSummaryModel {
        let (tenant, label) = split_stat_key(key);
        TestSummaryModel {
            label: label.to_string(),
            tenant: tenant.to_string(),
            latest_status: self
                .latest_status
                .clone()
                .unwrap_or_else(|| "NO_STATUS".to_string()),
            total_runs: self.total,
            passed_count: self.passed,
            failed_count: self.failed,
            cached_count: self.cached,
            flaky_count: self.flaky,
            no_status_count: self.no_status,
        }
    }
}

/// The key of a label's aggregate within a tenant: the label alone for the
/// shared namespace, so aggregates from before tenants keep their keys, and
/// `<tenant>\0<label>` otherwise. Labels never contain a NUL.
fn stat_key(tenant: &str, label: &str) -> String {
    if tenant.is_empty() {
        label.to_string()
    } else {
        format!("{tenant}\0{label}")
    }
}

/// The tenant and label of a [`stat_key`].
fn split_stat_key(key: &str) -> (&str, &str) {
    key.split_once('\0').unwrap_or(("", key))
}

/// Whether any tenant has an aggregate for `label`.
fn knows_label<A>(stats: &DashMap<String, A>, label: &str) -> bool {
    stats.contains_key(label)
        || stats
            .iter()
            .any(|entry| split_stat_key(entry.key()).1 == label)
}

/// A wait on `jsonl_lock` this long is logged: it serializes every history append.
const JSONL_LOCK_SLOW: std::time::Duration = std::time::Duration::from_secs(10);

/// Persistent storage for BES invocations.
///
/// Cheap to clone: every clone shares the same state.
#[derive(Debug, Clone)]
pub struct BesStorage {
    config: BesConfig,
    /// Builds still receiving events, plus [`FINALIZED_GRACE`] after they
    /// finish.
    invocations: Arc<DashMap<String, InvocationState>>,
    /// Every retained build, as the listing shows it.
    index: Arc<DashMap<String, BuildListItem>>,
    /// Running totals per tenant and target label ([`stat_key`]) over the
    /// global target history.
    target_stats: Arc<DashMap<String, TargetAggregate>>,
    /// Running totals per tenant and test label over the global test history.
    test_stats: Arc<DashMap<String, TestAggregate>>,
    /// Set once the per-label histories hold every record of the global
    /// histories. While unset, label lookups scan the global files.
    label_index_ready: Arc<AtomicBool>,
    /// Set once [`Self::warm_up`] has loaded the listing and the aggregates;
    /// until then a replica can serve builds while its history fills in.
    history_loaded: Arc<AtomicBool>,
    action_cache_log: Option<Arc<ActionCacheLog>>,
    live: Option<LiveBus>,
    metrics: Option<Arc<Metrics>>,
    role: Option<Role>,
    /// Serializes every JSONL append and every rewrite of the histories.
    ///
    /// Every publishing build appends to the same global files; each record
    /// is written with a single `write_all` under this lock, so records never
    /// interleave. A target or test execution is appended to its global and
    /// its per-label history, and folded into its aggregate, under one
    /// acquisition. Compaction and aggregate reloads hold it for their whole
    /// duration, so no append lands between a clear and a rescan.
    jsonl_lock: Arc<tokio::sync::Mutex<()>>,
    /// Set on a replica that journals its builds: each finished build's
    /// [`LeaderAnnex`] is kept for [`Self::take_annex`].
    annex_export: bool,
    annexes_out: Arc<DashMap<String, LeaderAnnex>>,
    /// Annexes a follower read from the journal, used instead of its own
    /// (empty) ActionCache log when the build finishes.
    annexes_in: Arc<DashMap<String, LeaderAnnex>>,
    /// Told the id of every build written out and dropped from memory.
    evicted: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    /// End time up to which the size cap evicted builds, from
    /// [`BesConfig::retention_floor_path`]; builds before it are past the
    /// retention like those older than `max_retention_days`.
    retention_floor: Arc<parking_lot::RwLock<Option<DateTime<Utc>>>>,
    /// Tenants of builds claimed before their first event was stored.
    claimed: Arc<DashMap<String, String>>,
    /// Streams of this replica feeding each build. A build a follower
    /// replayed from the journal has none.
    streams: Arc<DashMap<String, usize>>,
}

/// What a finished build's files hold that its events do not: the
/// ActionCache outcome and worker placement the leader recorded while it ran.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LeaderAnnex {
    pub cache_stats: BTreeMap<String, TargetCacheStats>,
    pub placements: WorkerPlacements,
}

/// Parses a JSONL line as a stream of concatenated values and returns every
/// complete record, plus the error that ended the stream, if any. A line
/// holding several concatenated objects (`{...}{...}`) yields each of them.
fn salvage_line<T: serde::de::DeserializeOwned>(line: &str) -> (Vec<T>, Option<serde_json::Error>) {
    let stream = serde_json::Deserializer::from_str(line).into_iter::<T>();
    let mut recovered = Vec::new();
    for item in stream {
        match item {
            Ok(value) => recovered.push(value),
            Err(e) => return (recovered, Some(e)),
        }
    }
    (recovered, None)
}

/// Visits every record of a JSONL file, streaming it. A missing file has no
/// records; unparsable records are logged and skipped.
fn for_each_record<T, F>(path: &Path, visit: F) -> std::io::Result<()>
where
    T: serde::de::DeserializeOwned,
    F: FnMut(T),
{
    for_each_record_upto(path, None, visit)
}

/// [`for_each_record`] limited to the lines that end within the first
/// `limit` bytes of the file, when a limit is given.
fn for_each_record_upto<T, F>(path: &Path, limit: Option<u64>, mut visit: F) -> std::io::Result<()>
where
    T: serde::de::DeserializeOwned,
    F: FnMut(T),
{
    for_each_line_upto(path, limit, |line| {
        let (records, error) = salvage_line::<T>(line);
        for record in records {
            visit(record);
        }
        if let Some(e) = error {
            warn!("Skipping unparsable record in {}: {}", path.display(), e);
        }
    })
}

/// Visits every non-blank, trimmed line of a file, streaming it, up to the
/// lines that end within the first `limit` bytes when a limit is given. A
/// missing file has no lines.
fn for_each_line_upto<F>(path: &Path, limit: Option<u64>, visit: F) -> std::io::Result<()>
where
    F: FnMut(&str),
{
    for_each_line_between(path, 0, limit, visit)
}

/// [`for_each_line_upto`] starting at byte `start`, which must begin a line.
fn for_each_line_between<F>(
    path: &Path,
    start: u64,
    limit: Option<u64>,
    mut visit: F,
) -> std::io::Result<()>
where
    F: FnMut(&str),
{
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(start))?;
    let reader = BufReader::with_capacity(1 << 20, file);
    let mut consumed: u64 = start;
    for line in reader.lines() {
        let line = line?;
        consumed += line.len() as u64 + 1;
        if limit.is_some_and(|max| consumed > max) {
            break;
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        visit(line);
    }
    Ok(())
}

/// The fields of a stored event that decide whether it is important,
/// deserialized without building the full JSON tree of the line.
#[derive(Deserialize, Default)]
struct EventHead {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    payload: Option<PayloadHead>,
}

/// The payload fields [`EventHead`] needs.
#[derive(Deserialize, Default)]
struct PayloadHead {
    #[serde(rename = "ActionExecuted", default)]
    action: Option<SuccessHead>,
    #[serde(rename = "Completed", default)]
    completed: Option<SuccessHead>,
    #[serde(rename = "TestResult", default)]
    test: Option<TestStatusHead>,
}

/// A payload's `success` flag.
#[derive(Deserialize, Default)]
struct SuccessHead {
    #[serde(default)]
    success: bool,
}

/// A `TestResult` payload's `status`.
#[derive(Deserialize, Default)]
struct TestStatusHead {
    #[serde(default)]
    status: i64,
}

/// The rule of [`is_important_event`], decided from the event head alone.
fn is_important_head(head: &EventHead) -> bool {
    let payload = head.payload.as_ref();
    match head.kind.as_str() {
        "Progress"
        | "NamedSetOfFiles"
        | "TargetConfigured"
        | "Configuration"
        | "ConvenienceSymlinksIdentified"
        | "Fetch"
        | "WorkspaceInfo" => false,
        "ActionExecuted" => !payload
            .and_then(|p| p.action.as_ref())
            .map(|a| a.success)
            .unwrap_or(false),
        "TargetComplete" => !payload
            .and_then(|p| p.completed.as_ref())
            .map(|c| c.success)
            .unwrap_or(false),
        "TestResult" => {
            payload
                .and_then(|p| p.test.as_ref())
                .map(|t| t.status)
                .unwrap_or(0)
                != OMITTED_TEST_STATUS
        }
        _ => true,
    }
}

/// Splits the global histories into one file per label, copying the records
/// within the first `targets_limit` and `tests_limit` bytes, then writes the
/// sentinel. Returns the number of records copied.
///
/// Records appended past those limits are already written to their label
/// files by the appender; copying them again would duplicate them.
fn migrate_label_index(
    config: &BesConfig,
    targets_limit: u64,
    tests_limit: u64,
) -> std::io::Result<usize> {
    std::fs::create_dir_all(config.target_labels_dir())?;
    std::fs::create_dir_all(config.test_labels_dir())?;
    let mut writer = LabelWriter::default();
    for_each_line_upto(&config.targets_path(), Some(targets_limit), |line| {
        migrate_line(&mut writer, line, |label| config.target_label_path(label));
    })?;
    writer.flush()?;
    for_each_line_upto(&config.tests_path(), Some(tests_limit), |line| {
        migrate_line(&mut writer, line, |label| config.test_label_path(label));
    })?;
    writer.flush()?;
    std::fs::write(config.label_index_sentinel(), b"")?;
    Ok(writer.migrated)
}

/// Routes the records of one global-history line to their label files.
///
/// A line holding one record is forwarded verbatim. A line holding several
/// concatenated records is split with the same rule `for_each_record` applies
/// when reading (the records up to the first unparsable one), and each record
/// is re-serialized, so the per-label history holds exactly what a scan of the
/// global history would return.
fn migrate_line(writer: &mut LabelWriter, line: &str, label_path: impl Fn(&str) -> PathBuf) {
    if let Ok(head) = serde_json::from_str::<LabelHead>(line) {
        writer.push(label_path(&head.label), line);
        return;
    }
    for record in serde_json::Deserializer::from_str(line)
        .into_iter::<Value>()
        .map_while(std::result::Result::ok)
    {
        if let Some(label) = record.get("label").and_then(Value::as_str) {
            writer.push(label_path(label), &record.to_string());
        }
    }
}

/// Buffers records per label file and appends them in batches of up to
/// [`Self::FLUSH_BYTES`], so each file is opened once per batch rather than
/// once per record.
#[derive(Default)]
struct LabelWriter {
    buffers: HashMap<PathBuf, Vec<u8>>,
    buffered: usize,
    migrated: usize,
}

impl LabelWriter {
    const FLUSH_BYTES: usize = 64 << 20;

    fn push(&mut self, path: PathBuf, line: &str) {
        let buffer = self.buffers.entry(path).or_default();
        buffer.extend_from_slice(line.as_bytes());
        buffer.push(b'\n');
        self.buffered += line.len() + 1;
        self.migrated += 1;
        if self.buffered >= Self::FLUSH_BYTES {
            if let Err(e) = self.flush() {
                warn!("label index flush failed: {}", e);
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.buffered = 0;
        for (path, data) in self.buffers.drain() {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)?;
            file.write_all(&data)?;
        }
        Ok(())
    }
}

/// The `label` field of a history record.
#[derive(Deserialize)]
struct LabelHead {
    label: String,
}

/// Every record of `path` that `keep` accepts, read on the blocking pool.
async fn read_records<T, F>(path: PathBuf, keep: F) -> Result<Vec<T>>
where
    T: serde::de::DeserializeOwned + Send + 'static,
    F: Fn(&T) -> bool + Send + 'static,
{
    let records = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<T>> {
        let mut out = Vec::new();
        for_each_record::<T, _>(&path, |record| {
            if keep(&record) {
                out.push(record);
            }
        })?;
        Ok(out)
    })
    .await
    .map_err(join_error)??;
    Ok(records)
}

/// Records a history page preallocates room for, whatever its `limit`.
const PAGE_PREALLOCATION: usize = 1024;

/// The records of `path` that `keep` accepts, newest recorded first: the
/// `limit` after skipping `offset`, and how many it accepted in all. It
/// holds at most `limit` records whatever the `offset`: a first page keeps
/// the newest while the file streams; a later one counts first and then
/// collects only its range, both passes over the same prefix of the file
/// so records appended in between do not shift it.
async fn read_newest<T, F>(path: PathBuf, keep: F, limit: usize, offset: usize) -> Result<Page<T>>
where
    T: serde::de::DeserializeOwned + Send + 'static,
    F: Fn(&T) -> bool + Send + 'static,
{
    let page = tokio::task::spawn_blocking(move || -> std::io::Result<Page<T>> {
        let capacity = limit.min(PAGE_PREALLOCATION);
        let mut total = 0;
        if offset == 0 {
            let mut newest = std::collections::VecDeque::with_capacity(capacity);
            for_each_record::<T, _>(&path, |record| {
                if keep(&record) {
                    total += 1;
                    if limit > 0 {
                        if newest.len() == limit {
                            newest.pop_front();
                        }
                        newest.push_back(record);
                    }
                }
            })?;
            return Ok(Page {
                items: newest.into_iter().rev().collect(),
                total,
            });
        }
        let length = match std::fs::metadata(&path) {
            Ok(metadata) => metadata.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e),
        };
        for_each_record_upto::<T, _>(&path, Some(length), |record| {
            if keep(&record) {
                total += 1;
            }
        })?;
        let end = total.saturating_sub(offset);
        let start = end.saturating_sub(limit);
        let mut items = Vec::with_capacity(capacity.min(end - start));
        let mut index = 0;
        for_each_record_upto::<T, _>(&path, Some(length), |record| {
            if keep(&record) {
                if (start..end).contains(&index) {
                    items.push(record);
                }
                index += 1;
            }
        })?;
        items.reverse();
        Ok(Page { items, total })
    })
    .await
    .map_err(join_error)??;
    Ok(page)
}

/// Writes `records` as JSON lines to `path` with [`write_atomically`].
async fn write_records_atomically<T: serde::Serialize>(path: &Path, records: &[T]) -> Result<()> {
    let mut data = Vec::new();
    for record in records {
        serde_json::to_writer(&mut data, record)?;
        data.push(b'\n');
    }
    write_atomically(path, data).await
}

/// The latest modification time of `dir` and of the files in it; `None`
/// when `dir` cannot be read.
async fn last_modified(dir: &Path) -> Option<std::time::SystemTime> {
    let mut latest = fs::metadata(dir).await.ok()?.modified().ok()?;
    let mut entries = fs::read_dir(dir).await.ok()?;
    while let Ok(Some(entry)) = entries.next_entry().await {
        if let Ok(modified) = entry.metadata().await.and_then(|m| m.modified()) {
            latest = latest.max(modified);
        }
    }
    Some(latest)
}

/// The files of `dir` when it holds nothing but empty files and has not
/// changed for [`EMPTY_DIR_GRACE`]: a build directory no event was ever
/// written to, as opposed to one a stream just created. `None` otherwise.
async fn stale_hollow_dir(dir: &Path) -> Option<Vec<PathBuf>> {
    let age = fs::metadata(dir)
        .await
        .ok()?
        .modified()
        .ok()?
        .elapsed()
        .ok()?;
    if age < EMPTY_DIR_GRACE {
        return None;
    }
    let mut entries = fs::read_dir(dir).await.ok()?;
    let mut files = Vec::new();
    while let Some(entry) = entries.next_entry().await.ok()? {
        let meta = entry.metadata().await.ok()?;
        if !meta.is_file() || meta.len() > 0 {
            return None;
        }
        files.push(entry.path());
    }
    Some(files)
}

/// The fields of a stored event [`summary_from_event_log`] reads.
#[derive(Deserialize, Default)]
struct LogEvent {
    #[serde(default)]
    payload: Option<LogPayload>,
}

#[derive(Deserialize, Default)]
struct LogPayload {
    #[serde(rename = "Started", default)]
    started: Option<LogStarted>,
    #[serde(rename = "Finished", default)]
    finished: Option<LogFinished>,
    #[serde(rename = "ActionExecuted", default)]
    action: Option<SuccessHead>,
    #[serde(rename = "BuildMetadata", default)]
    metadata: Option<LogMetadata>,
}

#[derive(Deserialize, Default)]
struct LogStarted {
    #[serde(default)]
    command: String,
    #[serde(default)]
    workspace_directory: String,
    #[serde(default)]
    start_time: Option<String>,
}

#[derive(Deserialize, Default)]
struct LogFinished {
    #[serde(default)]
    overall_success: bool,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    finish_time: Option<String>,
}

#[derive(Deserialize, Default)]
struct LogMetadata {
    #[serde(default)]
    metadata: BTreeMap<String, String>,
}

/// The summary of a build rebuilt from its stored event log: command,
/// workspace, times, action counts, metadata, its tenant, and the outcome of
/// `BuildFinished`, or [`BuildStatus::Interrupted`] without one.
fn summary_from_event_log(path: &Path, invocation_id: &str) -> std::io::Result<BuildSummary> {
    let tenant = path
        .parent()
        .and_then(|dir| std::fs::read_to_string(dir.join("tenant")).ok())
        .map(|tenant| tenant.trim().to_string())
        .unwrap_or_default();
    let mut summary = BuildSummary {
        invocation_id: invocation_id.to_string(),
        status: BuildStatus::Interrupted,
        tenant,
        ..Default::default()
    };
    for_each_line_upto(path, None, |line| {
        let Some(payload) = serde_json::from_str::<LogEvent>(line)
            .ok()
            .and_then(|e| e.payload)
        else {
            return;
        };
        if let Some(started) = payload.started {
            summary.command = started.command;
            summary.workspace = started.workspace_directory;
            summary.start_time = started.start_time;
        }
        if let Some(action) = payload.action {
            summary.total_actions += 1;
            if !action.success {
                summary.failed_actions += 1;
            }
        }
        if let Some(metadata) = payload.metadata {
            summary.metadata = metadata.metadata;
        }
        if let Some(finished) = payload.finished {
            summary.status = if finished.overall_success || finished.exit_code == Some(0) {
                BuildStatus::Success
            } else {
                BuildStatus::Failure
            };
            summary.end_time = finished.finish_time;
        }
    })?;
    Ok(summary)
}

/// The whole command line Bazel reports, unstructured, for `bazel run`: its
/// structured "original" command line redacts only the binary's arguments.
const BAZEL_REDACTED: &str = "REDACTED";

/// Collects [`BuildInputs`] from the stored events that carry them.
#[derive(Default)]
struct InputsReader {
    inputs: BuildInputs,
    unstructured: Vec<String>,
    original: Vec<String>,
    seen: HashSet<&'static str>,
}

impl InputsReader {
    const KINDS: [&'static str; 4] = [
        "UnstructuredCommandLine",
        "StructuredCommandLine",
        "OptionsParsed",
        "WorkspaceStatus",
    ];

    fn wants(kind: &str) -> bool {
        Self::KINDS.contains(&kind)
    }

    /// Takes what `event` carries; whether every input event has been seen.
    fn absorb(&mut self, event: &Value) -> bool {
        let kind = event.get("kind").and_then(|k| k.as_str()).unwrap_or("");
        let Some(&kind) = Self::KINDS.iter().find(|k| **k == kind) else {
            return false;
        };
        let payload = &event["payload"][kind];
        match kind {
            "UnstructuredCommandLine" => self.unstructured = strings(payload, "args"),
            "StructuredCommandLine" => match payload["command_line_label"].as_str() {
                Some("original") => {
                    self.original = strings(payload, "args");
                    return false;
                }
                Some("canonical") => {
                    self.inputs.starlark_options = strings(payload, "args")
                        .into_iter()
                        .filter(|arg| is_starlark_option(arg))
                        .collect();
                }
                _ => return false,
            },
            "OptionsParsed" => {
                self.inputs.options = strings(payload, "cmd_line");
                self.inputs.explicit_options = strings(payload, "explicit_cmd_line");
                self.inputs.startup_options = strings(payload, "startup_options");
            }
            _ => {
                for item in payload["item"].as_array().into_iter().flatten() {
                    if let (Some(k), Some(v)) = (item["key"].as_str(), item["value"].as_str()) {
                        self.inputs
                            .workspace_status
                            .insert(k.to_string(), v.to_string());
                    }
                }
            }
        }
        self.seen.insert(kind);
        self.seen.len() == Self::KINDS.len()
    }

    fn finish(mut self) -> BuildInputs {
        self.inputs.command_line =
            if self.unstructured == [BAZEL_REDACTED] && !self.original.is_empty() {
                self.original
            } else {
                self.unstructured
            };
        for arg in &self.inputs.command_line {
            if let Some((name, value)) = arg
                .strip_prefix("--client_env=")
                .and_then(|pair| pair.split_once('='))
            {
                self.inputs.env.insert(name.to_string(), value.to_string());
            }
        }
        self.inputs
    }
}

/// Whether `arg` sets a Starlark build setting: `--@repo//...`,
/// `--//...` or their `--no` forms.
fn is_starlark_option(arg: &str) -> bool {
    let name = arg.strip_prefix("--").unwrap_or("");
    let name = name
        .strip_prefix("no")
        .filter(|rest| rest.starts_with(['@', '/']))
        .unwrap_or(name);
    name.starts_with('@') || name.starts_with("//")
}

/// The strings of the array `key` of `payload`.
fn strings(payload: &Value, key: &str) -> Vec<String> {
    payload[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(String::from))
        .collect()
}

/// [`BesStorage::get_build_inputs`] for a persisted build: parses in full
/// only the lines whose kind carries an input, redacted as served.
fn read_build_inputs(path: &Path) -> std::io::Result<BuildInputs> {
    let mut inputs = InputsReader::default();
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(inputs.finish()),
        Err(e) => return Err(e),
    };
    for line in BufReader::with_capacity(1 << 20, file).lines() {
        let line = line?;
        let head: EventHead = serde_json::from_str(&line).unwrap_or_default();
        if !InputsReader::wants(&head.kind) {
            continue;
        }
        let Ok(mut event) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        super::redact::event(&mut event);
        if inputs.absorb(&event) {
            break;
        }
    }
    Ok(inputs.finish())
}

/// The CAS blob of the Bazel profile in a stored `BuildToolLogs` event.
fn profile_blob_of(event: &Value) -> Option<(String, i64)> {
    if event.get("kind").and_then(|k| k.as_str()) != Some("BuildToolLogs") {
        return None;
    }
    event["payload"]["BuildToolLogs"]["log"]
        .as_array()?
        .iter()
        .find(|log| {
            log["name"]
                .as_str()
                .is_some_and(|name| name.ends_with("profile.gz") || name.ends_with("profile.json"))
        })
        .and_then(|log| {
            let hash = log["digest"].as_str().filter(|h| !h.is_empty())?;
            Some((hash.to_string(), log["length"].as_i64()?))
        })
}

/// Writes `value` as JSON to `path` with [`write_atomically`].
async fn write_records_atomically_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
    write_atomically(path, serde_json::to_vec(value)?).await
}

/// A blocking task that panicked or was cancelled, as an I/O error.
fn join_error(error: JoinError) -> std::io::Error {
    std::io::Error::other(error.to_string())
}

/// Whether `query` is a case-insensitive substring of `label` or `kind`; an
/// empty query matches everything.
fn label_matches(label: &str, kind: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let query = query.to_lowercase();
    label.to_lowercase().contains(&query) || kind.to_lowercase().contains(&query)
}

/// Opaque listing cursor: the sort key of the last item served.
fn cursor_of(item: &BuildListItem) -> String {
    format!(
        "{}|{}",
        item.start_time.as_deref().unwrap_or(""),
        item.invocation_id
    )
}

/// Listing order key: start time, then invocation id. The listing sorts it
/// descending.
fn sort_key(item: &BuildListItem) -> (String, String) {
    (
        item.start_time.clone().unwrap_or_default(),
        item.invocation_id.clone(),
    )
}

/// Inverse of [`cursor_of`].
fn parse_cursor(cursor: &str) -> Option<(String, String)> {
    let (start, id) = cursor.rsplit_once('|')?;
    Some((start.to_string(), id.to_string()))
}

/// Parses an RFC 3339 timestamp into UTC; `None` for absent or invalid input.
/// A top-level directory of the store, as [`measure_store`] finds it.
struct StoredDir {
    path: PathBuf,
    modified: Option<DateTime<Utc>>,
    bytes: u64,
}

/// A build on disk, as the size cap weighs it.
struct StoredBuild {
    ended: DateTime<Utc>,
    id: String,
    bytes: u64,
}

/// Bytes allocated under `data_dir`, and each of its top-level directories.
fn measure_store(data_dir: &Path) -> std::io::Result<(u64, Vec<StoredDir>)> {
    let mut total = 0u64;
    let mut dirs = Vec::new();
    for entry in std::fs::read_dir(data_dir)? {
        let entry = entry?;
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            let bytes = allocated_bytes(&entry.path());
            total += bytes;
            dirs.push(StoredDir {
                path: entry.path(),
                modified: metadata.modified().ok().map(DateTime::<Utc>::from),
                bytes,
            });
        } else {
            total += allocated(&metadata);
        }
    }
    Ok((total, dirs))
}

/// Bytes allocated under `path`; what vanishes mid-walk counts as zero.
fn allocated_bytes(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.metadata() {
            Ok(metadata) if metadata.is_dir() => allocated_bytes(&entry.path()),
            Ok(metadata) => allocated(&metadata),
            Err(_) => 0,
        })
        .sum()
}

/// Disk blocks of a file rather than its length: most BES files are small.
fn allocated(metadata: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.blocks() * 512
}

fn parse_rfc3339(value: Option<&str>) -> Option<DateTime<Utc>> {
    value
        .and_then(|v| DateTime::parse_from_rfc3339(v).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

/// How far before its build an action may start and still count as run by
/// it, for clock skew between the client and the build start.
const ACTION_START_SKEW: chrono::Duration = chrono::Duration::minutes(1);

/// Wall time of an action that ran in the build started at `build_start`.
///
/// Bazel replays a cached test result with the `ActionExecuted` times of the
/// run that produced it, days before the build: such an action, or one
/// without both times, counts as zero.
fn action_duration_ms(
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
    build_start: Option<DateTime<Utc>>,
) -> u64 {
    let (Some(start), Some(end)) = (start, end) else {
        return 0;
    };
    if build_start.is_some_and(|build| start < build - ACTION_START_SKEW) {
        return 0;
    }
    (end - start).num_milliseconds().max(0) as u64
}

impl BesStorage {
    /// Opens the store at `config.data_dir`, creating its directories.
    ///
    /// The listing index and the aggregates start empty; [`Self::warm_up`]
    /// loads them. Starts the per-label index migration when it has not
    /// completed.
    pub async fn new(config: BesConfig) -> Result<Self> {
        fs::create_dir_all(&config.data_dir).await?;
        let storage = Self {
            config,
            invocations: Arc::new(DashMap::new()),
            index: Arc::new(DashMap::new()),
            target_stats: Arc::new(DashMap::new()),
            test_stats: Arc::new(DashMap::new()),
            label_index_ready: Arc::new(AtomicBool::new(false)),
            history_loaded: Arc::new(AtomicBool::new(false)),
            action_cache_log: None,
            live: None,
            metrics: None,
            role: None,
            jsonl_lock: Arc::new(tokio::sync::Mutex::new(())),
            annex_export: false,
            annexes_out: Arc::new(DashMap::new()),
            annexes_in: Arc::new(DashMap::new()),
            evicted: None,
            retention_floor: Arc::new(parking_lot::RwLock::new(None)),
            claimed: Arc::new(DashMap::new()),
            streams: Arc::new(DashMap::new()),
        };
        if let Ok(floor) = fs::read_to_string(storage.config.retention_floor_path()).await {
            let parsed = parse_rfc3339(Some(floor.trim()));
            if parsed.is_none() {
                warn!(
                    "BES: ignoring the unreadable retention floor {:?}",
                    floor.trim()
                );
            }
            *storage.retention_floor.write() = parsed;
        }
        fs::create_dir_all(storage.config.target_labels_dir()).await?;
        fs::create_dir_all(storage.config.test_labels_dir()).await?;
        storage.ensure_label_index();
        Ok(storage)
    }

    /// Loads the listing index and the aggregates from disk.
    ///
    /// Safe to run while builds are streaming: an index entry written by a
    /// live build is kept, the scan only fills the builds it lacks.
    pub async fn warm_up(&self) -> Result<()> {
        self.load_index().await?;
        self.reload_aggregates().await?;
        self.history_loaded.store(true, Ordering::Release);
        Ok(())
    }

    /// Whether the build listing and the target and test aggregates hold
    /// everything on disk yet.
    pub fn history_loaded(&self) -> bool {
        self.history_loaded.load(Ordering::Acquire)
    }

    /// Marks the per-label index ready when its sentinel exists; otherwise
    /// migrates the global histories into it in the background.
    ///
    /// The migration copies only the bytes the global files hold when it
    /// starts: every later append writes its label file itself. The index is
    /// marked ready once the migration succeeds; on failure label lookups
    /// keep scanning the global files.
    fn ensure_label_index(&self) {
        if self.config.label_index_sentinel().exists() {
            self.label_index_ready.store(true, Ordering::Release);
            return;
        }
        let targets_limit = std::fs::metadata(self.config.targets_path())
            .map(|m| m.len())
            .unwrap_or(0);
        let tests_limit = std::fs::metadata(self.config.tests_path())
            .map(|m| m.len())
            .unwrap_or(0);
        let config = self.config.clone();
        let ready = self.label_index_ready.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let result = tokio::task::spawn_blocking(move || {
                migrate_label_index(&config, targets_limit, tests_limit)
            })
            .await;
            match result {
                Ok(Ok(records)) => {
                    ready.store(true, Ordering::Release);
                    info!(
                        "BES label index built: {} records in {:?}",
                        records,
                        started.elapsed()
                    );
                }
                Ok(Err(e)) => warn!("BES label index migration failed: {}", e),
                Err(e) => warn!("BES label index migration panicked: {}", e),
            }
        });
    }

    /// Waits up to five seconds for the per-label index to become ready.
    #[cfg(test)]
    pub(crate) async fn wait_label_index(&self) {
        for _ in 0..500 {
            if self.label_index_ready.load(Ordering::Acquire) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("label index never became ready");
    }

    /// Keeps the [`LeaderAnnex`] of every build that finishes here, for the
    /// journal to carry to the followers.
    pub fn with_annex_export(mut self) -> Self {
        self.annex_export = true;
        self
    }

    /// Sends the id of every build once it is written out and dropped from
    /// memory, final summary included.
    pub fn with_evicted(mut self, evicted: tokio::sync::mpsc::UnboundedSender<String>) -> Self {
        self.evicted = Some(evicted);
        self
    }

    /// The annex of a build that finished since the last call.
    pub fn take_annex(&self, invocation_id: &str) -> Option<LeaderAnnex> {
        self.annexes_out
            .remove(invocation_id)
            .map(|(_, annex)| annex)
    }

    /// Supplies the annex the leader journaled for a build this replica
    /// follows, used when it finishes here.
    pub fn put_annex(&self, invocation_id: &str, annex: LeaderAnnex) {
        self.annexes_in.insert(invocation_id.to_string(), annex);
    }

    /// The configuration this storage was opened with.
    pub fn config(&self) -> &BesConfig {
        &self.config
    }

    /// Whether the build finished and its files are written.
    pub fn is_finished_on_disk(&self, invocation_id: &str) -> bool {
        !self.invocations.contains_key(invocation_id)
            && self.config.summary_path(invocation_id).exists()
    }

    /// Whether a build on disk is older than the retention, by its summary.
    pub async fn is_past_retention(&self, invocation_id: &str) -> bool {
        let Some(cutoff) = self.retention_cutoff() else {
            return false;
        };
        let Ok(summary) = self.load_summary_from_disk(invocation_id).await else {
            return false;
        };
        parse_rfc3339(
            summary
                .end_time
                .as_deref()
                .or(summary.start_time.as_deref()),
        )
        .is_some_and(|when| when < cutoff)
    }

    /// Whether this process holds the in-memory state of a running build.
    pub fn has_live_state(&self, invocation_id: &str) -> bool {
        self.invocations.contains_key(invocation_id)
    }

    /// Drops what a previous process left of an unfinished build (its
    /// partial files and listing entry) so it can be rebuilt from its first
    /// event: the in-memory state its later events need died with that
    /// process.
    pub async fn discard_partial(&self, invocation_id: &str) -> Result<()> {
        self.invocations.remove(invocation_id);
        self.index.remove(invocation_id);
        let dir = self.config.invocation_dir(invocation_id);
        match fs::remove_dir_all(&dir).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Takes in a finished build whose files were copied into its directory:
    /// lists it and folds its target and test executions into the histories
    /// and aggregates. Any partial state held for it is dropped.
    pub async fn import_invocation(&self, invocation_id: &str) -> Result<()> {
        let started = std::time::Instant::now();
        self.invocations.remove(invocation_id);
        info!(
            "BES import {}: partial state dropped after {:?}",
            invocation_id,
            started.elapsed()
        );
        let summary = self.load_summary_from_disk(invocation_id).await?;
        self.index
            .insert(invocation_id.to_string(), BuildListItem::from(&summary));
        let targets: Vec<TargetExecution> =
            read_records(self.config.invocation_targets_path(invocation_id), |_| true).await?;
        let tests: Vec<TestExecution> =
            read_records(self.config.invocation_tests_path(invocation_id), |_| true).await?;
        info!(
            "BES import {}: {} targets and {} tests read after {:?}",
            invocation_id,
            targets.len(),
            tests.len(),
            started.elapsed()
        );
        self.append_target_executions(&targets).await?;
        self.append_test_executions(&tests).await?;
        info!(
            "BES import {}: histories appended after {:?}",
            invocation_id,
            started.elapsed()
        );
        Ok(())
    }

    /// Rebuilds the per-label index from the global histories, for when they
    /// were written behind this storage's back (a bootstrap from the archive).
    pub fn reindex_labels(&self) {
        let _ = std::fs::remove_file(self.config.label_index_sentinel());
        self.label_index_ready.store(false, Ordering::Release);
        self.ensure_label_index();
    }

    /// Publishes build and target updates, console output and failed actions
    /// on `bus` as events arrive.
    pub fn with_live_bus(mut self, bus: LiveBus) -> Self {
        self.live = Some(bus);
        self
    }

    fn publish(&self, event: LiveEvent) {
        if let Some(bus) = &self.live {
            bus.publish(event);
        }
    }

    /// Joins the ActionCache hits and misses recorded in `log` into each
    /// finished build's target executions.
    pub fn with_action_cache_log(mut self, log: Arc<ActionCacheLog>) -> Self {
        self.action_cache_log = Some(log);
        self
    }

    /// Exports each finished build's status, duration and critical path.
    pub fn with_metrics(mut self, metrics: Arc<Metrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Exports builds only while `role` leads: every replica finishes every
    /// build, the followers from the journal, and each would count it.
    pub fn with_role(mut self, role: Role) -> Self {
        self.role = Some(role);
        self
    }

    fn build_metrics(&self) -> Option<&Metrics> {
        let leads = self.role.as_ref().is_none_or(Role::is_leader);
        self.metrics.as_deref().filter(|_| leads)
    }

    /// Starts the housekeeping task: every `ABANDONED_CHECK_INTERVAL` it
    /// closes the builds whose stream ended without a finish, every
    /// `MAINTENANCE_INTERVAL` it evicts finished and idle invocations from
    /// memory, and every `retention_interval` it applies the configured
    /// retention.
    ///
    /// The first retention pass runs one full `retention_interval` after
    /// the task starts. During a rolling update the new instance runs beside
    /// the one it replaces, which keeps appending to the histories a
    /// retention pass rewrites. The size it starts with is measured at once.
    pub fn spawn_maintenance(&self, role: Role) {
        let storage = self.clone();
        tokio::spawn(async move {
            if let Err(e) = storage.measure_disk().await {
                warn!("BES: measuring the store failed: {}", e);
            }
            let mut last_retention = Instant::now();
            let mut last_sweep: Option<Instant> = None;
            let mut leading_since: Option<Instant> = None;
            let mut interval = tokio::time::interval(ABANDONED_CHECK_INTERVAL);
            loop {
                interval.tick().await;
                leading_since = match (role.is_leader(), leading_since) {
                    (true, None) => Some(Instant::now()),
                    (true, since) => since,
                    (false, _) => None,
                };
                storage.close_abandoned(leading_since).await;
                if last_retention.elapsed() >= storage.config.retention_interval {
                    if let Err(e) = storage.apply_retention().await {
                        warn!("BES retention pass failed: {}", e);
                    }
                    last_retention = Instant::now();
                }
                if last_sweep.is_some_and(|at| at.elapsed() < MAINTENANCE_INTERVAL) {
                    continue;
                }
                last_sweep = Some(Instant::now());
                storage.sweep_invocations().await;
                storage.recover_orphans().await;
            }
        });
    }

    /// The ActionCache outcome and placements of a build: the annex the
    /// leader journaled, or this replica's own record.
    async fn leader_annex(&self, invocation_id: &str) -> LeaderAnnex {
        if let Some((_, annex)) = self.annexes_in.remove(invocation_id) {
            return annex;
        }
        let Some(log) = &self.action_cache_log else {
            return LeaderAnnex::default();
        };
        LeaderAnnex {
            cache_stats: log.snapshot(invocation_id).await,
            placements: log.placements(invocation_id).await,
        }
    }

    /// Persists the non-empty parts of `annex` to `cache.json` and
    /// `placements.json` in the build's directory.
    async fn persist_annex(&self, invocation_id: &str, annex: &LeaderAnnex) {
        let dir = self.config.invocation_dir(invocation_id);
        let files = [
            (
                "cache.json",
                !annex.cache_stats.is_empty(),
                serde_json::to_vec(&annex.cache_stats),
            ),
            (
                "placements.json",
                !annex.placements.is_empty(),
                serde_json::to_vec(&annex.placements),
            ),
        ];
        for (name, present, json) in files {
            if !present {
                continue;
            }
            match json {
                Ok(json) => {
                    if let Err(e) = fs::write(dir.join(name), json).await {
                        warn!("Failed to persist {} for {}: {}", name, invocation_id, e);
                    }
                }
                Err(e) => warn!("Failed to serialize {} for {}: {}", name, invocation_id, e),
            }
        }
    }

    /// Which worker produced each output of a build's remote executions:
    /// the persisted record, or the live one while the build runs.
    pub async fn get_placements(&self, invocation_id: &str) -> WorkerPlacements {
        let path = self
            .config
            .invocation_dir(invocation_id)
            .join("placements.json");
        match fs::read(&path).await {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                warn!("Unreadable placements for {}: {}", invocation_id, e);
                WorkerPlacements::default()
            }),
            Err(_) => match &self.action_cache_log {
                Some(log) => log.placements(invocation_id).await,
                None => WorkerPlacements::default(),
            },
        }
    }

    /// Takes `jsonl_lock`, recording how long the wait took.
    async fn lock_jsonl(&self) -> tokio::sync::MutexGuard<'_, ()> {
        let waiting = std::time::Instant::now();
        let guard = self.jsonl_lock.lock().await;
        self.record_store("lock_wait", waiting);
        if waiting.elapsed() > JSONL_LOCK_SLOW {
            warn!("BES jsonl lock taken after {:?}", waiting.elapsed());
        }
        guard
    }

    fn record_store(&self, phase: &str, since: std::time::Instant) {
        if let Some(metrics) = &self.metrics {
            metrics.record_bes_store(phase, since.elapsed());
        }
    }

    /// Appends one newline-terminated record to `path` under `jsonl_lock`.
    async fn append_record(&self, path: &Path, record: &[u8]) -> Result<()> {
        let _jsonl = self.lock_jsonl().await;
        self.append_record_locked(path, record).await
    }

    /// Appends one newline-terminated record with a single write. The caller
    /// holds `jsonl_lock`.
    async fn append_record_locked(&self, path: &Path, record: &[u8]) -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .write(true)
            .open(path)
            .await?;
        file.write_all(record).await?;
        file.flush().await?;
        Ok(())
    }

    /// Binds `invocation_id` to the tenant that publishes it, or refuses with
    /// the tenant that already owns it: a stream may only add events to a
    /// build of its own tenant. The first claim of a tenant other than the
    /// shared one is written to the build's directory, so the build keeps it
    /// when its summary has to be rebuilt from the events.
    pub async fn claim_tenant(
        &self,
        invocation_id: &str,
        tenant: &Tenant,
    ) -> std::result::Result<(), String> {
        let owner = |known: &str| {
            if known == tenant.as_str() {
                Ok(())
            } else {
                Err(known.to_string())
            }
        };
        if let Some(state) = self.invocations.get(invocation_id) {
            return owner(&state.summary.tenant);
        }
        if let Some(build) = self.index.get(invocation_id) {
            return owner(&build.tenant);
        }
        if let Ok(stored) = fs::read_to_string(self.config.tenant_path(invocation_id)).await {
            return owner(stored.trim());
        }
        match self.claimed.entry(invocation_id.to_string()) {
            dashmap::mapref::entry::Entry::Occupied(known) => owner(known.get()),
            dashmap::mapref::entry::Entry::Vacant(slot) => {
                slot.insert(tenant.as_str().to_string());
                if !tenant.is_shared() {
                    let written = async {
                        fs::create_dir_all(self.config.invocation_dir(invocation_id)).await?;
                        fs::write(self.config.tenant_path(invocation_id), tenant.as_str()).await
                    };
                    if let Err(e) = written.await {
                        warn!(
                            "Failed to record the tenant of build {}: {}",
                            invocation_id, e
                        );
                    }
                }
                Ok(())
            }
        }
    }

    /// Records one build event: appends it to the invocation's event log,
    /// updates the in-memory summary and listing entry, and publishes the
    /// resulting live updates.
    ///
    /// On `BuildFinished` or `last_message` the build's summary, console and
    /// target executions are persisted once; `last_message` also evicts the
    /// build from memory. A `last_message` for a build already evicted, as
    /// when a stream is retried after the grace period, is only appended to
    /// the event log.
    ///
    /// The `invocations` entry guard is never held across an `.await`: the
    /// map's readers run on the same runtime threads.
    pub async fn store_event(&self, invocation_id: &str, event: BuildEvent) -> Result<()> {
        let started = std::time::Instant::now();
        let stored = self.store_event_timed(invocation_id, event).await;
        self.record_store("event", started);
        stored
    }

    async fn store_event_timed(&self, invocation_id: &str, event: BuildEvent) -> Result<()> {
        let event_json = build_event_to_json(&event);
        let is_final = event.last_message;

        fs::create_dir_all(self.config.invocation_dir(invocation_id)).await?;

        let mut record = serde_json::to_vec(&event_json)?;
        record.push(b'\n');
        self.append_record(&self.config.events_path(invocation_id), &record)
            .await?;

        if is_final && !self.invocations.contains_key(invocation_id) {
            return Ok(());
        }

        let is_finished = matches!(&event.payload, Some(Payload::Finished(_)));
        let index_now;
        {
            let mut entry = self
                .invocations
                .entry(invocation_id.to_string())
                .or_insert_with(|| {
                    let mut state = InvocationState::new(invocation_id);
                    if let Some((_, tenant)) = self.claimed.remove(invocation_id) {
                        state.summary.tenant = tenant;
                    }
                    state
                });
            let state = entry.value_mut();
            state.last_event_at = Instant::now();
            state.stream_ended_at = None;
            update_summary(&mut state.summary, &mut state.known_targets, &event);
            if matches!(&event.payload, Some(Payload::BuildMetrics(_))) {
                state.has_metrics = true;
            }
            self.publish_deltas(invocation_id, state, &event, &event_json);

            match &event.payload {
                Some(Payload::Configured(configured)) => {
                    if let Some(id) = &event.id {
                        if let Some(label) = target_label_from_id(id) {
                            state
                                .target_kinds
                                .insert(label, configured.target_kind.clone());
                        }
                    }
                }
                Some(Payload::Action(action)) => {
                    let build_start = parse_rfc3339(state.summary.start_time.as_deref());
                    update_action_metrics(&mut state.action_metrics, action, build_start);
                }
                Some(Payload::BuildToolLogs(logs)) => {
                    if let (Some(metrics), Some(critical_path)) =
                        (self.build_metrics(), critical_path_of(logs))
                    {
                        metrics
                            .record_bes_critical_path(command_label(&state.summary), critical_path);
                    }
                }
                Some(Payload::Progress(progress)) => {
                    state.console.feed(&progress.stderr);
                    state.console.feed(&progress.stdout);
                    if let Some((from, lines)) = state.console.take_delta() {
                        self.publish(LiveEvent::LogAppended {
                            invocation_id: invocation_id.to_string(),
                            from,
                            lines,
                        });
                    }
                }
                _ => {}
            }

            if summary_changed(&event) {
                self.index.insert(
                    invocation_id.to_string(),
                    BuildListItem::from(&state.summary),
                );
            }

            index_now = (is_final || is_finished) && !state.indexed;
            if index_now && state.summary.status == BuildStatus::InProgress {
                close_unfinished(&mut state.summary);
                self.index.insert(
                    invocation_id.to_string(),
                    BuildListItem::from(&state.summary),
                );
            }
            if index_now {
                state.indexed = true;
                state.finalized_at = Some(Instant::now());
            }
        }

        if index_now {
            let snapshot = self
                .invocations
                .get(invocation_id)
                .map(|state| state.value().clone());
            if let Some(state) = snapshot {
                self.persist_finished(invocation_id, &state).await?;
            }
        }
        if is_final {
            self.evict(invocation_id).await?;
        }
        Ok(())
    }

    /// Writes the summary, console and target executions of a finished build,
    /// refreshes its listing entry and publishes its targets.
    async fn persist_finished(&self, invocation_id: &str, state: &InvocationState) -> Result<()> {
        let summary_json = serde_json::to_string_pretty(&state.summary)?;
        write_atomically(&self.config.summary_path(invocation_id), summary_json).await?;
        fs::write(self.console_path(invocation_id), state.console.render()).await?;
        self.index.insert(
            invocation_id.to_string(),
            BuildListItem::from(&state.summary),
        );
        if let Some(metrics) = self.build_metrics() {
            if let Some(status) = final_status_label(&state.summary) {
                metrics.record_bes_build(
                    command_label(&state.summary),
                    status,
                    Duration::from_millis(state.summary.duration_ms),
                );
            }
        }
        let annex = self.leader_annex(invocation_id).await;
        self.persist_annex(invocation_id, &annex).await;
        let cache_stats = annex.cache_stats.clone();
        if self.annex_export {
            self.annexes_out.insert(invocation_id.to_string(), annex);
        }
        let events = self.load_index_events(invocation_id).await?;
        let targets = self
            .index_invocation_targets(
                invocation_id,
                &events,
                &state.target_kinds,
                &state.summary,
                &state.action_metrics,
                &cache_stats,
            )
            .await?;
        debug!("Finalized invocation {}", invocation_id);
        if self.live.is_some() {
            self.publish(LiveEvent::TargetsUpdated {
                invocation_id: invocation_id.to_string(),
                targets,
            });
        }
        Ok(())
    }

    /// Removes an invocation from memory, persisting everything not yet on
    /// disk and rewriting its summary with the last state seen.
    async fn evict(&self, invocation_id: &str) -> Result<()> {
        let Some((_, state)) = self.invocations.remove(invocation_id) else {
            return Ok(());
        };
        if !state.indexed {
            self.persist_finished(invocation_id, &state).await?;
        } else {
            let summary_json = serde_json::to_string_pretty(&state.summary)?;
            write_atomically(&self.config.summary_path(invocation_id), summary_json).await?;
        }
        if let Some(evicted) = &self.evicted {
            let _ = evicted.send(invocation_id.to_string());
        }
        Ok(())
    }

    /// Records that a stream feeding `invocation_id` ended without its
    /// finish: unless Bazel resumes it within [`STREAM_RESUME_GRACE`], the
    /// build is closed as interrupted.
    pub fn stream_ended(&self, invocation_id: &str) {
        if let Some(mut state) = self.invocations.get_mut(invocation_id) {
            if state.finalized_at.is_none() {
                state.stream_ended_at = Some(Instant::now());
            }
        }
    }

    /// A stream of this replica feeds `invocation_id`, again or for the
    /// first time; [`Self::stream_detached`] when it stops.
    pub fn stream_resumed(&self, invocation_id: &str) {
        *self.streams.entry(invocation_id.to_string()).or_insert(0) += 1;
        if let Some(mut state) = self.invocations.get_mut(invocation_id) {
            state.stream_ended_at = None;
        }
    }

    /// Bazel sent an event of `invocation_id` at `at`.
    pub fn record_event_time(&self, invocation_id: &str, at: DateTime<Utc>) {
        if let Some(mut state) = self.invocations.get_mut(invocation_id) {
            if state.last_event_time.is_none_or(|latest| latest < at) {
                state.last_event_time = Some(at);
            }
        }
    }

    /// A stream that fed `invocation_id` is gone, finished or not.
    pub fn stream_detached(&self, invocation_id: &str) {
        self.streams.remove_if_mut(invocation_id, |_, count| {
            *count = count.saturating_sub(1);
            *count == 0
        });
    }

    /// Closes as interrupted, at its last event, every build whose stream
    /// ended without a finish more than [`STREAM_RESUME_GRACE`] ago, and
    /// publishes it. Eviction archives it, and the followers take it from
    /// the archive.
    ///
    /// On the leader (`leading_since` set) it also closes the builds no
    /// stream of this replica has fed, silent for the same grace since their
    /// last event or since this replica leads: a follower that replayed them
    /// from the journal and then took over sees no stream end if Bazel never
    /// comes back to it.
    async fn close_abandoned(&self, leading_since: Option<Instant>) {
        let abandoned: Vec<String> = self
            .invocations
            .iter()
            .filter(|entry| {
                let state = entry.value();
                if state.finalized_at.is_some() {
                    return false;
                }
                match (state.stream_ended_at, leading_since) {
                    (Some(at), _) => at.elapsed() >= STREAM_RESUME_GRACE,
                    (None, Some(since)) => {
                        !self.streams.contains_key(entry.key())
                            && state.last_event_at.max(since).elapsed() >= STREAM_RESUME_GRACE
                    }
                    (None, None) => false,
                }
            })
            .map(|entry| entry.key().clone())
            .collect();
        for invocation_id in abandoned {
            let item = {
                let Some(mut entry) = self.invocations.get_mut(&invocation_id) else {
                    continue;
                };
                let state = entry.value_mut();
                let silent =
                    chrono::Duration::from_std(state.last_event_at.elapsed()).unwrap_or_default();
                let end = state.last_event_time.unwrap_or_else(|| Utc::now() - silent);
                close_unfinished_at(&mut state.summary, end);
                BuildListItem::from(&state.summary)
            };
            if let Err(e) = self.evict(&invocation_id).await {
                warn!("Failed to close build {}: {}", invocation_id, e);
                continue;
            }
            self.index.insert(invocation_id.clone(), item.clone());
            info!(
                "BES invocation {} interrupted: its stream ended without BuildFinished",
                invocation_id
            );
            self.publish(LiveEvent::BuildUpdated {
                build: Box::new(item),
            });
        }
    }

    /// Evicts builds past their [`FINALIZED_GRACE`] and builds silent for
    /// [`IDLE_EVICTION`].
    async fn sweep_invocations(&self) {
        let now = Instant::now();
        let stale: Vec<String> = self
            .invocations
            .iter()
            .filter(|entry| {
                let state = entry.value();
                match state.finalized_at {
                    Some(at) => now.duration_since(at) >= FINALIZED_GRACE,
                    None => now.duration_since(state.last_event_at) >= IDLE_EVICTION,
                }
            })
            .map(|entry| entry.key().clone())
            .collect();
        for invocation_id in stale {
            self.annexes_out.remove(&invocation_id);
            if let Err(e) = self.evict(&invocation_id).await {
                warn!("Failed to evict invocation {}: {}", invocation_id, e);
            }
        }
    }

    /// Starts the task that keeps the action counts of running builds
    /// current: Bazel reports them in `BuildMetrics` only when a build ends,
    /// and per action only with `--build_event_publish_all_actions`. A no-op
    /// without a live bus or an ActionCache log.
    pub fn spawn_live_counters(&self) {
        if self.live.is_none() || self.action_cache_log.is_none() {
            return;
        }
        let storage = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(LIVE_COUNTERS_INTERVAL);
            loop {
                interval.tick().await;
                storage.refresh_live_counters().await;
            }
        });
    }

    /// Sets each running build's action counts from the ActionCache lookups
    /// recorded for it (hits are cached actions, misses executed ones) and
    /// publishes the builds whose counts changed.
    async fn refresh_live_counters(&self) {
        let Some(log) = &self.action_cache_log else {
            return;
        };
        let running: Vec<String> = self
            .invocations
            .iter()
            .filter(|e| !e.value().has_metrics && e.value().finalized_at.is_none())
            .map(|e| e.key().clone())
            .collect();
        for invocation_id in running {
            let stats = log.snapshot(&invocation_id).await;
            let (hits, misses) = stats
                .values()
                .fold((0u64, 0u64), |(h, m), s| (h + s.hits, m + s.misses));
            let item = {
                let Some(mut entry) = self.invocations.get_mut(&invocation_id) else {
                    continue;
                };
                let state = entry.value_mut();
                let summary = &mut state.summary;
                let total = hits + misses;
                if state.has_metrics
                    || (summary.total_actions >= total
                        && summary.cached_actions == hits
                        && summary.local_actions == misses)
                {
                    continue;
                }
                summary.total_actions = summary.total_actions.max(total);
                summary.cached_actions = hits;
                summary.remote_cache_hits = hits;
                summary.local_actions = misses;
                BuildListItem::from(&*summary)
            };
            self.index.insert(invocation_id, item.clone());
            self.publish(LiveEvent::BuildUpdated {
                build: Box::new(item),
            });
        }
    }

    /// Closes the builds the listing shows in progress that no stream is
    /// feeding: rebuilds each summary from its event log and persists it.
    async fn recover_orphans(&self) {
        let candidates: Vec<String> = self
            .index
            .iter()
            .filter(|entry| {
                entry.value().status == BuildStatus::InProgress
                    && !self.invocations.contains_key(entry.key())
            })
            .map(|entry| entry.key().clone())
            .collect();
        let mut recovered = 0usize;
        for invocation_id in candidates {
            match self.recover_orphan(&invocation_id).await {
                Ok(true) => recovered += 1,
                Ok(false) => {}
                Err(e) => warn!("Failed to recover build {}: {}", invocation_id, e),
            }
        }
        if recovered > 0 {
            info!("BES recovered {} interrupted builds", recovered);
        }
    }

    /// Persists the summary of one orphaned build once nothing in its
    /// directory changed for [`ORPHAN_GRACE`]. A build whose stream ended
    /// before any event was logged (only its console was) is closed as
    /// interrupted too. Whether it did.
    async fn recover_orphan(&self, invocation_id: &str) -> Result<bool> {
        let Some(modified) = last_modified(&self.config.invocation_dir(invocation_id)).await else {
            return Ok(false);
        };
        if modified.elapsed().map_or(true, |age| age < ORPHAN_GRACE) {
            return Ok(false);
        }
        let events_path = self.config.events_path(invocation_id);
        let id = invocation_id.to_string();
        let mut summary = if events_path.exists() {
            tokio::task::spawn_blocking(move || summary_from_event_log(&events_path, &id))
                .await
                .map_err(join_error)??
        } else {
            BuildSummary {
                invocation_id: id,
                status: BuildStatus::Interrupted,
                ..Default::default()
            }
        };
        if summary.end_time.is_none() {
            summary.end_time = Some(DateTime::<Utc>::from(modified).to_rfc3339());
        }
        fill_duration(&mut summary);
        if self.invocations.contains_key(invocation_id) {
            return Ok(false);
        }
        write_atomically(
            &self.config.summary_path(invocation_id),
            serde_json::to_string_pretty(&summary)?,
        )
        .await?;
        let item = BuildListItem::from(&summary);
        self.index.insert(invocation_id.to_string(), item.clone());
        self.publish(LiveEvent::BuildUpdated {
            build: Box::new(item),
        });
        Ok(true)
    }

    /// Publishes the live updates an event causes: summary changes, target
    /// completions and failed actions. Console output is published where the
    /// console is fed.
    fn publish_deltas(
        &self,
        invocation_id: &str,
        entry: &InvocationState,
        event: &BuildEvent,
        event_json: &Value,
    ) {
        if self.live.is_none() {
            return;
        }
        match &event.payload {
            Some(Payload::Started(_))
            | Some(Payload::Expanded(_))
            | Some(Payload::BuildMetadata(_))
            | Some(Payload::BuildMetrics(_))
            | Some(Payload::Finished(_)) => {
                self.publish(LiveEvent::BuildUpdated {
                    build: Box::new(BuildListItem::from(&entry.summary)),
                });
            }
            Some(Payload::Completed(completed)) => {
                if let Some(label) = event.id.as_ref().and_then(target_label_from_id) {
                    self.publish(LiveEvent::TargetCompleted {
                        invocation_id: invocation_id.to_string(),
                        label,
                        success: completed.success,
                    });
                }
            }
            Some(Payload::Action(action)) if !action.success => {
                if let Some(action) = event_json
                    .get("payload")
                    .and_then(|p| p.get("ActionExecuted"))
                {
                    self.publish(LiveEvent::ActionFailed {
                        invocation_id: invocation_id.to_string(),
                        action: action.clone(),
                    });
                }
            }
            _ => {}
        }
    }

    /// Persists whatever a build reported and releases it from memory. Called
    /// when its event stream ends.
    pub async fn finalize(&self, invocation_id: &str) -> Result<()> {
        self.evict(invocation_id).await
    }

    /// Every retained build, newest first, from the in-memory index.
    pub async fn list_builds(&self) -> Result<Vec<BuildListItem>> {
        let mut builds: Vec<BuildListItem> = self
            .index
            .iter()
            .map(|entry| entry.value().clone())
            .collect();
        builds.sort_by_key(|b| std::cmp::Reverse(sort_key(b)));
        Ok(builds)
    }

    /// One page of the builds matching `filter`, newest first.
    ///
    /// `cursor` is the `next_cursor` of the previous page; the page after it
    /// starts at the first build that sorts below it, so builds added since
    /// never repeat an item. `limit` is clamped to `1..=MAX_PAGE_SIZE`.
    pub async fn list_builds_page(
        &self,
        limit: usize,
        cursor: Option<&str>,
        filter: impl Fn(&BuildListItem) -> bool,
    ) -> Result<BuildPage> {
        let limit = limit.clamp(1, MAX_PAGE_SIZE);
        let after = cursor.and_then(parse_cursor);
        let all = self.list_builds().await?;
        let matching: Vec<BuildListItem> = all.into_iter().filter(|b| filter(b)).collect();
        let total = matching.len();
        let start = match &after {
            Some(key) => matching
                .iter()
                .position(|b| sort_key(b) < *key)
                .unwrap_or(total),
            None => 0,
        };
        let page: Vec<BuildListItem> = matching.into_iter().skip(start).take(limit).collect();
        let next_cursor = if start + page.len() < total {
            page.last().map(cursor_of)
        } else {
            None
        };
        Ok(BuildPage {
            builds: page,
            next_cursor,
            total,
        })
    }

    /// The summary of one build, live or persisted; `None` when unknown.
    pub async fn get_build(&self, invocation_id: &str) -> Result<Option<BuildSummary>> {
        if let Some(entry) = self.invocations.get(invocation_id) {
            return Ok(Some(entry.summary.clone()));
        }
        if !self.config.invocation_dir(invocation_id).exists() {
            return Ok(None);
        }
        self.load_summary_from_disk(invocation_id).await.map(Some)
    }

    /// The action executions of one build aggregated per mnemonic, ranked by
    /// total action time, then by mnemonic.
    ///
    /// Reads every event of the build through [`Self::get_events`], so a
    /// running build and a persisted one are answered alike. Actions without
    /// a mnemonic are grouped as `unknown`.
    pub async fn get_action_timeline(&self, invocation_id: &str) -> Result<Vec<MnemonicTimeline>> {
        let events = self.get_events(invocation_id, false).await?;
        let mut by_mnemonic: HashMap<String, MnemonicTimeline> = HashMap::new();
        let build_start = events
            .iter()
            .find_map(|event| parse_rfc3339(event["payload"]["Started"]["start_time"].as_str()));

        for event in &events {
            if event.get("kind").and_then(Value::as_str) != Some("ActionExecuted") {
                continue;
            }
            let Some(action) = event.get("payload").and_then(|p| p.get("ActionExecuted")) else {
                continue;
            };
            let mnemonic = action
                .get("type")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_string();
            let label = action.get("label").and_then(Value::as_str).unwrap_or("");
            let success = action
                .get("success")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let start = parse_rfc3339(action.get("start_time").and_then(Value::as_str));
            let end = parse_rfc3339(action.get("end_time").and_then(Value::as_str));
            let duration_ms = action_duration_ms(start, end, build_start);

            let entry = by_mnemonic
                .entry(mnemonic.clone())
                .or_insert_with(|| MnemonicTimeline {
                    mnemonic,
                    ..Default::default()
                });
            entry.action_count += 1;
            entry.total_duration_ms += duration_ms;
            if !success {
                entry.failed_count += 1;
            }
            if let Some(s) = start {
                let s = s.to_rfc3339();
                if entry
                    .min_start
                    .as_deref()
                    .is_none_or(|min| s.as_str() < min)
                {
                    entry.min_start = Some(s);
                }
            }
            if let Some(e) = end {
                let e = e.to_rfc3339();
                if entry.max_end.as_deref().is_none_or(|max| e.as_str() > max) {
                    entry.max_end = Some(e);
                }
            }
            if duration_ms > entry.longest_duration_ms {
                entry.longest_duration_ms = duration_ms;
                entry.longest_label = (!label.is_empty()).then(|| label.to_string());
            }
        }

        let mut timeline: Vec<MnemonicTimeline> = by_mnemonic.into_values().collect();
        timeline.sort_by(|a, b| {
            b.total_duration_ms
                .cmp(&a.total_duration_ms)
                .then_with(|| a.mnemonic.cmp(&b.mnemonic))
        });
        Ok(timeline)
    }

    /// The events of one build as stored, oldest first. With
    /// `important_only`, only those `is_important_event` keeps; from disk
    /// the filter runs per line before a line is parsed in full.
    pub async fn get_events(
        &self,
        invocation_id: &str,
        important_only: bool,
    ) -> Result<Vec<Value>> {
        let mut events = if important_only {
            self.load_important_events_from_disk(invocation_id).await?
        } else {
            self.load_events_from_disk(invocation_id).await?
        };
        events.iter_mut().for_each(super::redact::event);
        Ok(events)
    }

    /// The command line, options, client environment and workspace status a
    /// build reported, or `None` for an unknown build. Reads only until the
    /// three events that carry them are found.
    pub async fn get_build_inputs(&self, invocation_id: &str) -> Result<Option<BuildInputs>> {
        if !self.config.invocation_dir(invocation_id).exists() {
            return Ok(None);
        }
        let path = self.config.events_path(invocation_id);
        let inputs = tokio::task::spawn_blocking(move || read_build_inputs(&path))
            .await
            .map_err(join_error)??;
        Ok(Some(inputs))
    }

    /// The CAS blob (hash, size) of the Bazel profile a build announced in
    /// `BuildToolLogs`, or `None` when it announced none. Reads only the
    /// `BuildToolLogs` events.
    pub async fn get_profile_blob(&self, invocation_id: &str) -> Result<Option<(String, i64)>> {
        let path = self.config.events_path(invocation_id);
        let found =
            tokio::task::spawn_blocking(move || -> std::io::Result<Option<(String, i64)>> {
                let mut found = None;
                for_each_line_upto(&path, None, |line| {
                    let head: EventHead = serde_json::from_str(line).unwrap_or_default();
                    if head.kind != "BuildToolLogs" {
                        return;
                    }
                    if let Ok(event) = serde_json::from_str::<Value>(line) {
                        found = profile_blob_of(&event).or(found.take());
                    }
                })?;
                Ok(found)
            })
            .await
            .map_err(join_error)??;
        Ok(found)
    }

    /// The profile summary saved for a finished build, if any.
    pub async fn get_saved_profile(&self, invocation_id: &str) -> Result<Option<BuildProfile>> {
        match fs::read(
            self.config
                .invocation_dir(invocation_id)
                .join("profile.json"),
        )
        .await
        {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Saves the profile summary of a build that is no longer running, so
    /// later requests skip the CAS read and the parse.
    pub async fn save_profile(&self, invocation_id: &str, profile: &BuildProfile) -> Result<()> {
        if self.invocations.contains_key(invocation_id) {
            return Ok(());
        }
        let path = self
            .config
            .invocation_dir(invocation_id)
            .join("profile.json");
        write_records_atomically_json(&path, profile).await
    }

    /// Rendered console of a persisted build.
    fn console_path(&self, invocation_id: &str) -> PathBuf {
        self.config
            .invocation_dir(invocation_id)
            .join("console.log")
    }

    /// Bazel's console output of one build, as a terminal shows it at the
    /// end; empty when none was recorded.
    pub async fn get_console(&self, invocation_id: &str) -> Result<String> {
        if let Some(entry) = self.invocations.get(invocation_id) {
            return Ok(entry.console.render());
        }
        match fs::read_to_string(self.console_path(invocation_id)).await {
            Ok(text) => Ok(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(e.into()),
        }
    }

    /// Actions the ActionCache could not serve for this build, by target and
    /// mnemonic, most misses first.
    pub async fn get_misses(&self, invocation_id: &str) -> Result<Vec<TargetCacheMiss>> {
        let mut misses: Vec<TargetCacheMiss> = self
            .get_build_targets(invocation_id)
            .await?
            .into_iter()
            .flat_map(|t| {
                t.missed_mnemonics
                    .iter()
                    .map(|(mnemonic, count)| TargetCacheMiss {
                        label: t.label.clone(),
                        mnemonic: mnemonic.clone(),
                        misses: *count,
                        hits: t.cache_hits,
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        misses.sort_by(|a, b| b.misses.cmp(&a.misses).then_with(|| a.label.cmp(&b.label)));
        Ok(misses)
    }

    #[cfg(test)]
    async fn append_target_execution(&self, execution: &TargetExecution) -> Result<()> {
        self.append_target_executions(std::slice::from_ref(execution))
            .await
    }

    #[cfg(test)]
    async fn append_test_execution(&self, execution: &TestExecution) -> Result<()> {
        self.append_test_executions(std::slice::from_ref(execution))
            .await
    }

    /// Appends the target executions of a build to the global and the
    /// per-label histories and folds them into their aggregates, all under
    /// one `jsonl_lock` acquisition.
    async fn append_target_executions(&self, executions: &[TargetExecution]) -> Result<()> {
        if executions.is_empty() {
            return Ok(());
        }
        let _jsonl = self.lock_jsonl().await;
        self.append_histories_locked(
            &self.config.targets_path(),
            executions,
            |execution| &execution.label,
            |label| self.config.target_label_path(label),
        )
        .await?;
        for execution in executions {
            self.target_stats
                .entry(stat_key(&execution.tenant, &execution.label))
                .or_default()
                .add(execution);
        }
        Ok(())
    }

    /// [`Self::append_target_executions`] for test executions.
    async fn append_test_executions(&self, executions: &[TestExecution]) -> Result<()> {
        if executions.is_empty() {
            return Ok(());
        }
        let _jsonl = self.lock_jsonl().await;
        self.append_histories_locked(
            &self.config.tests_path(),
            executions,
            |execution| &execution.label,
            |label| self.config.test_label_path(label),
        )
        .await?;
        for execution in executions {
            self.test_stats
                .entry(stat_key(&execution.tenant, &execution.label))
                .or_default()
                .add(execution);
        }
        Ok(())
    }

    /// Writes `records` to the global history `global` and each to its
    /// label file, in their order: one append per file, not two per record,
    /// so a build of thousands of targets opens each file once.
    async fn append_histories_locked<T: Serialize>(
        &self,
        global: &Path,
        records: &[T],
        label_of: impl for<'a> Fn(&'a T) -> &'a str,
        label_path: impl Fn(&str) -> PathBuf,
    ) -> Result<()> {
        let mut all = Vec::new();
        let mut by_label: HashMap<&str, Vec<u8>> = HashMap::new();
        for record in records {
            let start = all.len();
            serde_json::to_writer(&mut all, record)?;
            all.push(b'\n');
            by_label
                .entry(label_of(record))
                .or_default()
                .extend_from_slice(&all[start..]);
        }
        let mut writes = vec![(global.to_path_buf(), all)];
        writes.extend(
            by_label
                .into_iter()
                .map(|(label, lines)| (label_path(label), lines)),
        );
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            for (path, lines) in writes {
                std::io::Write::write_all(
                    &mut std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)?,
                    &lines,
                )?;
            }
            Ok(())
        })
        .await
        .map_err(join_error)??;
        Ok(())
    }

    /// Adds every persisted build missing from the listing index.
    async fn load_index(&self) -> Result<()> {
        let mut entries = fs::read_dir(&self.config.data_dir).await?;
        let mut loaded = 0usize;
        let mut removed = 0usize;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if !self.config.is_invocation_dir(&path) {
                continue;
            }
            let Some(invocation_id) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !self.invocations.contains_key(invocation_id) {
                if let Some(files) = stale_hollow_dir(&path).await {
                    for file in files {
                        let _ = fs::remove_file(file).await;
                    }
                    if fs::remove_dir(&path).await.is_ok() {
                        removed += 1;
                    }
                    continue;
                }
            }
            let summary = self.load_summary_from_disk(invocation_id).await?;
            self.index
                .entry(invocation_id.to_string())
                .or_insert_with(|| BuildListItem::from(&summary));
            loaded += 1;
        }
        info!(
            "BES index loaded: {} builds, {} empty directories removed",
            loaded, removed
        );
        Ok(())
    }

    /// Rebuilds the per-label aggregates from the global histories without
    /// holding `jsonl_lock` for the scan, which takes about a minute on a
    /// month of builds and would stall every BES append behind it.
    ///
    /// The lengths of both histories are taken under the lock; everything
    /// before them is folded into fresh aggregates without it. Under the lock
    /// again, the records appended meanwhile are folded in and the fresh
    /// aggregates replace the served ones: each record counts once, and
    /// readers see the previous aggregates until then, never an empty map.
    async fn reload_aggregates(&self) -> Result<()> {
        let marks = {
            let _jsonl = self.lock_jsonl().await;
            (
                file_len(&self.config.targets_path()).await,
                file_len(&self.config.tests_path()).await,
            )
        };
        let fresh = self
            .fold_histories(Aggregates::default(), (0, 0), Some(marks))
            .await?;
        let _jsonl = self.lock_jsonl().await;
        let held = std::time::Instant::now();
        let fresh = self.fold_histories(fresh, marks, None).await?;
        self.target_stats
            .retain(|label, _| fresh.targets.contains_key(label));
        self.test_stats
            .retain(|label, _| fresh.tests.contains_key(label));
        for (label, aggregate) in fresh.targets {
            self.target_stats.insert(label, aggregate);
        }
        for (label, aggregate) in fresh.tests {
            self.test_stats.insert(label, aggregate);
        }
        self.record_store("maintenance", held);
        info!(
            "BES aggregates loaded: {} targets, {} tests",
            self.target_stats.len(),
            self.test_stats.len()
        );
        Ok(())
    }

    /// Folds the history records from byte offsets `from` (targets, tests)
    /// up to `upto`, or to the end, into `into`.
    async fn fold_histories(
        &self,
        mut into: Aggregates,
        from: (u64, u64),
        upto: Option<(u64, u64)>,
    ) -> Result<Aggregates> {
        let targets_path = self.config.targets_path();
        let tests_path = self.config.tests_path();
        tokio::task::spawn_blocking(move || -> std::io::Result<Aggregates> {
            for_each_line_between(&targets_path, from.0, upto.map(|u| u.0), |line| {
                let (records, error) = salvage_line::<TargetExecution>(line);
                for ex in records {
                    into.targets
                        .entry(stat_key(&ex.tenant, &ex.label))
                        .or_default()
                        .add(&ex);
                }
                if let Some(e) = error {
                    warn!(
                        "Skipping unparsable record in {}: {}",
                        targets_path.display(),
                        e
                    );
                }
            })?;
            for_each_line_between(&tests_path, from.1, upto.map(|u| u.1), |line| {
                let (records, error) = salvage_line::<TestExecution>(line);
                for ex in records {
                    into.tests
                        .entry(stat_key(&ex.tenant, &ex.label))
                        .or_default()
                        .add(&ex);
                }
                if let Some(e) = error {
                    warn!(
                        "Skipping unparsable record in {}: {}",
                        tests_path.display(),
                        e
                    );
                }
            })?;
            Ok(into)
        })
        .await
        .map_err(join_error)?
        .map_err(Into::into)
    }

    /// [`Self::reload_aggregates`] for a caller that holds `jsonl_lock`.
    async fn reload_aggregates_locked(&self) -> Result<()> {
        let targets_path = self.config.targets_path();
        let tests_path = self.config.tests_path();
        let target_stats = self.target_stats.clone();
        let test_stats = self.test_stats.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            target_stats.clear();
            test_stats.clear();
            for_each_record::<TargetExecution, _>(&targets_path, |ex| {
                target_stats
                    .entry(stat_key(&ex.tenant, &ex.label))
                    .or_default()
                    .add(&ex);
            })?;
            for_each_record::<TestExecution, _>(&tests_path, |ex| {
                test_stats
                    .entry(stat_key(&ex.tenant, &ex.label))
                    .or_default()
                    .add(&ex);
            })?;
            Ok(())
        })
        .await
        .map_err(join_error)??;
        info!(
            "BES aggregates loaded: {} targets, {} tests",
            self.target_stats.len(),
            self.test_stats.len()
        );
        Ok(())
    }

    /// Every known target with its aggregate, most executed first.
    #[cfg(test)]
    async fn list_targets(&self) -> Result<Vec<TargetSummaryModel>> {
        self.list_targets_where(|_| true).await
    }

    /// Every known target with its aggregate, most executed first, over the tenants `visible` keeps, by name
    /// (empty for the shared namespace): one aggregate per tenant and label.
    pub async fn list_targets_where(
        &self,
        visible: impl Fn(&str) -> bool,
    ) -> Result<Vec<TargetSummaryModel>> {
        let mut summaries: Vec<TargetSummaryModel> = self
            .target_stats
            .iter()
            .filter(|entry| visible(split_stat_key(entry.key()).0))
            .map(|entry| entry.value().summary(entry.key()))
            .collect();
        summaries.sort_by(|a, b| {
            b.total_executions
                .cmp(&a.total_executions)
                .then_with(|| a.label.cmp(&b.label))
        });
        Ok(summaries)
    }

    /// One page of [`Self::list_targets_where`], keeping the targets whose label or
    /// kind contains `query` (case-insensitive) and, when given, whose latest
    /// status is `status`. `limit` is clamped to `1..=MAX_PAGE_SIZE`.
    pub async fn list_targets_page(
        &self,
        limit: usize,
        offset: usize,
        query: &str,
        status: Option<TargetExecutionStatus>,
        visible: impl Fn(&str) -> bool,
    ) -> Result<Page<TargetSummaryModel>> {
        let matching: Vec<TargetSummaryModel> = self
            .list_targets_where(visible)
            .await?
            .into_iter()
            .filter(|t| label_matches(&t.label, &t.target_kind, query))
            .filter(|t| status.is_none_or(|s| t.latest_status == s))
            .collect();
        Ok(Page::slice(matching, limit, offset))
    }

    /// One page of [`Self::list_tests_where`], keeping the tests whose label
    /// contains `query` (case-insensitive). `limit` is clamped to
    /// `1..=MAX_PAGE_SIZE`.
    pub async fn list_tests_page(
        &self,
        limit: usize,
        offset: usize,
        query: &str,
        visible: impl Fn(&str) -> bool,
    ) -> Result<Page<TestSummaryModel>> {
        let matching: Vec<TestSummaryModel> = self
            .list_tests_where(visible)
            .await?
            .into_iter()
            .filter(|t| label_matches(&t.label, "", query))
            .collect();
        Ok(Page::slice(matching, limit, offset))
    }

    /// Target executions of one build, sorted by label: from the build's own
    /// targets file. Empty for an unknown build and for one still running,
    /// whose file is written when it finishes.
    ///
    /// A build kept from before per-build files is selected once from the
    /// global history, which spans every retained build, and saved as its
    /// own file for the next read.
    pub async fn get_build_targets(&self, invocation_id: &str) -> Result<Vec<TargetExecution>> {
        let own = self.config.invocation_targets_path(invocation_id);
        let mut targets: Vec<TargetExecution> = if own.exists() {
            read_records(own, |_: &TargetExecution| true).await?
        } else if self.invocations.contains_key(invocation_id)
            || !self.config.invocation_dir(invocation_id).exists()
        {
            Vec::new()
        } else {
            let wanted = invocation_id.to_string();
            let targets = read_records(self.config.targets_path(), move |ex: &TargetExecution| {
                ex.invocation_id == wanted
            })
            .await?;
            let mut targets = targets;
            for target in &mut targets {
                super::redact::env(&mut target.env_vars);
            }
            let has_events = self.config.events_path(invocation_id).exists();
            let saved = if has_events || !targets.is_empty() {
                write_records_atomically(&own, &targets).await
            } else {
                Ok(())
            };
            if let Err(e) = saved {
                warn!("Could not save the targets of {invocation_id}: {e}");
            }
            targets
        };
        targets.sort_by(|a, b| a.label.cmp(&b.label));
        for target in &mut targets {
            super::redact::env(&mut target.env_vars);
        }
        Ok(targets)
    }

    /// Every retained execution of one target, oldest build first: read from
    /// its label file once the per-label index is ready, from the global
    /// history until then.
    #[cfg(test)]
    async fn get_target_history(&self, label: &str) -> Result<Vec<TargetExecution>> {
        if self.history_loaded() && !knows_label(&self.target_stats, label) {
            return Ok(Vec::new());
        }
        let indexed = self.label_index_ready.load(Ordering::Acquire);
        let path = if indexed {
            self.config.target_label_path(label)
        } else {
            self.config.targets_path()
        };
        let wanted = label.to_string();
        let mut history = read_records(path, move |ex: &TargetExecution| {
            indexed || ex.label == wanted
        })
        .await?;
        history.sort_by(|a, b| {
            a.build_start_time
                .cmp(&b.build_start_time)
                .then_with(|| a.invocation_id.cmp(&b.invocation_id))
        });
        for execution in &mut history {
            super::redact::env(&mut execution.env_vars);
        }
        Ok(history)
    }

    /// A page of the executions of `label` that `sees` lets through by
    /// their build's tenant (a build of no known tenant only when
    /// `sees_platform`), newest recorded first, with how many there are.
    /// Only the page stays in memory.
    pub async fn get_target_history_page(
        &self,
        label: &str,
        limit: usize,
        offset: usize,
        sees: impl Fn(&str) -> bool + Send + 'static,
        sees_platform: bool,
    ) -> Result<Page<TargetExecution>> {
        if self.history_loaded() && !knows_label(&self.target_stats, label) {
            return Ok(Page {
                items: Vec::new(),
                total: 0,
            });
        }
        let indexed = self.label_index_ready.load(Ordering::Acquire);
        let path = if indexed {
            self.config.target_label_path(label)
        } else {
            self.config.targets_path()
        };
        let wanted = label.to_string();
        let storage = self.clone();
        let mut page = read_newest(
            path,
            move |ex: &TargetExecution| {
                (indexed || ex.label == wanted)
                    && match storage.tenant_of(&ex.invocation_id) {
                        Some(tenant) => sees(&tenant),
                        None => sees_platform,
                    }
            },
            limit,
            offset,
        )
        .await?;
        for execution in &mut page.items {
            super::redact::env(&mut execution.env_vars);
        }
        Ok(page)
    }

    /// [`Self::get_target_history_page`] for the runs of the test `label`.
    pub async fn get_test_history_page(
        &self,
        label: &str,
        limit: usize,
        offset: usize,
        sees: impl Fn(&str) -> bool + Send + 'static,
        sees_platform: bool,
    ) -> Result<Page<TestExecution>> {
        if self.history_loaded() && !knows_label(&self.test_stats, label) {
            return Ok(Page {
                items: Vec::new(),
                total: 0,
            });
        }
        let indexed = self.label_index_ready.load(Ordering::Acquire);
        let path = if indexed {
            self.config.test_label_path(label)
        } else {
            self.config.tests_path()
        };
        let wanted = label.to_string();
        let storage = self.clone();
        read_newest(
            path,
            move |ex: &TestExecution| {
                (indexed || ex.label == wanted)
                    && match storage.tenant_of(&ex.invocation_id) {
                        Some(tenant) => sees(&tenant),
                        None => sees_platform,
                    }
            },
            limit,
            offset,
        )
        .await
    }

    /// Every known test with its aggregate, most run first.
    #[cfg(test)]
    async fn list_tests(&self) -> Result<Vec<TestSummaryModel>> {
        self.list_tests_where(|_| true).await
    }

    /// Every known test with its aggregate, most run first, over the tenants
    /// `visible` keeps.
    pub async fn list_tests_where(
        &self,
        visible: impl Fn(&str) -> bool,
    ) -> Result<Vec<TestSummaryModel>> {
        let mut summaries: Vec<TestSummaryModel> = self
            .test_stats
            .iter()
            .filter(|entry| visible(split_stat_key(entry.key()).0))
            .map(|entry| entry.value().summary(entry.key()))
            .collect();
        summaries.sort_by(|a, b| {
            b.total_runs
                .cmp(&a.total_runs)
                .then_with(|| a.label.cmp(&b.label))
        });
        Ok(summaries)
    }

    /// Every retained run of one test, oldest first: read from its label file
    /// once the per-label index is ready, from the global history until then.
    #[cfg(test)]
    async fn get_test_history(&self, label: &str) -> Result<Vec<TestExecution>> {
        if self.history_loaded() && !knows_label(&self.test_stats, label) {
            return Ok(Vec::new());
        }
        let indexed = self.label_index_ready.load(Ordering::Acquire);
        let path = if indexed {
            self.config.test_label_path(label)
        } else {
            self.config.tests_path()
        };
        let wanted = label.to_string();
        let mut history = read_records(path, move |ex: &TestExecution| {
            indexed || ex.label == wanted
        })
        .await?;
        history.sort_by(|a, b| {
            a.start_time
                .cmp(&b.start_time)
                .then_with(|| a.invocation_id.cmp(&b.invocation_id))
        });
        Ok(history)
    }

    /// Totals over every retained build, from the listing index.
    #[cfg(test)]
    async fn stats(&self) -> Result<GlobalStats> {
        self.stats_where(|_| true).await
    }

    /// The tenant that published `invocation_id`, empty for the shared
    /// namespace; `None` for a build this replica does not hold.
    pub fn tenant_of(&self, invocation_id: &str) -> Option<String> {
        if let Some(state) = self.invocations.get(invocation_id) {
            return Some(state.summary.tenant.clone());
        }
        self.index
            .get(invocation_id)
            .map(|build| build.tenant.clone())
    }

    /// Totals over the retained builds `visible` keeps, from the listing index.
    pub async fn stats_where(
        &self,
        visible: impl Fn(&BuildListItem) -> bool,
    ) -> Result<GlobalStats> {
        let mut oldest: Option<DateTime<Utc>> = None;
        let mut stats = GlobalStats {
            since: None,
            total_builds: 0,
            in_progress_builds: 0,
            successful_builds: 0,
            failed_builds: 0,
            interrupted_builds: 0,
            probe_builds: 0,
            total_actions: 0,
            executed_actions: 0,
            cached_actions: 0,
            failed_actions: 0,
        };
        for entry in self.index.iter() {
            let build = entry.value();
            if !visible(build) {
                continue;
            }
            stats.total_builds += 1;
            let probe = is_failed_probe(build.status, &build.metadata);
            match build.status {
                _ if probe => stats.probe_builds += 1,
                BuildStatus::InProgress => stats.in_progress_builds += 1,
                BuildStatus::Success => stats.successful_builds += 1,
                BuildStatus::Failure => stats.failed_builds += 1,
                BuildStatus::Interrupted => stats.interrupted_builds += 1,
            }
            stats.total_actions += build.total_actions;
            stats.executed_actions += build.local_actions;
            stats.cached_actions += build.cached_actions;
            if !probe {
                stats.failed_actions += build.failed_actions;
            }
            let at = parse_rfc3339(build.start_time.as_deref())
                .or_else(|| parse_rfc3339(build.end_time.as_deref()));
            oldest = match (oldest, at) {
                (Some(oldest), Some(at)) => Some(oldest.min(at)),
                (oldest, at) => oldest.or(at),
            };
        }
        stats.since = oldest.map(|at| at.to_rfc3339());
        Ok(stats)
    }

    /// Builds that ended before this are past the retention: the later of
    /// `max_retention_days` ago and the floor the size cap left.
    pub fn retention_cutoff(&self) -> Option<DateTime<Utc>> {
        let by_age = self
            .config
            .max_retention_days
            .map(|days| Utc::now() - chrono::Duration::days(i64::from(days)));
        by_age.max(*self.retention_floor.read())
    }

    /// Deletes every build not in memory that ended (or, lacking an end,
    /// started) before [`Self::retention_cutoff`]. Then, when the store is
    /// over `max_size_bytes`, raises the floor to the end of the newest
    /// build that has to go for the store to fall to
    /// [`SIZE_CAP_TARGET_PERCENT`] of the cap, persists it and deletes up to
    /// it. Each build counts with its share of the histories, which
    /// compaction shrinks along with it. Builds that ended within one
    /// `retention_interval` are never evicted for size. Compacts the histories to the builds that remain. A
    /// build with no recorded time is aged by its directory's modification
    /// time. Returns the number deleted.
    pub async fn apply_retention(&self) -> Result<usize> {
        let aged = match self.retention_cutoff() {
            Some(cutoff) => self.remove_builds_before(cutoff).await?,
            None => 0,
        };
        if aged > 0 {
            info!(
                "BES retention: removed {} builds that ended before {}",
                aged,
                self.retention_cutoff()
                    .map(|c| c.to_rfc3339())
                    .unwrap_or_default()
            );
            self.compact_histories().await?;
        }
        let (total, builds) = self.measure_disk().await?;
        let mut evicted = 0;
        if let Some(max) = self.config.max_size_bytes.filter(|max| total > *max) {
            let target = max / 100 * SIZE_CAP_TARGET_PERCENT;
            let newest_evictable = Utc::now()
                - chrono::Duration::from_std(self.config.retention_interval)
                    .unwrap_or(chrono::Duration::zero());
            let in_builds: u64 = builds.iter().map(|build| build.bytes).sum();
            let share = total as f64 / in_builds.max(1) as f64;
            let mut freed = 0u64;
            let mut floor = None;
            for build in builds.iter().filter(|build| {
                build.ended < newest_evictable && !self.invocations.contains_key(&build.id)
            }) {
                if total.saturating_sub(freed) <= target {
                    break;
                }
                freed += (build.bytes as f64 * share) as u64;
                floor = Some(build.ended);
            }
            if total.saturating_sub(freed) > target {
                warn!(
                    "BES retention: about {} bytes left after evicting every build older than one retention interval, above the {} byte cap",
                    total.saturating_sub(freed),
                    max
                );
            }
            if let Some(floor) = floor {
                let floor = floor + chrono::Duration::nanoseconds(1);
                self.raise_retention_floor(floor).await?;
                evicted = self.remove_builds_before(floor).await?;
                info!(
                    "BES retention: {} bytes, over the {} byte cap: removed {} builds that ended before {} (about {} bytes with their history)",
                    total,
                    max,
                    evicted,
                    floor.to_rfc3339(),
                    freed
                );
            }
        }
        if evicted > 0 {
            self.compact_histories().await?;
            self.measure_disk().await?;
        }
        Ok(aged + evicted)
    }

    /// Persists `floor` as the retention floor unless it is older than the
    /// current one, before any build is deleted under it.
    async fn raise_retention_floor(&self, floor: DateTime<Utc>) -> Result<()> {
        if self
            .retention_floor
            .read()
            .is_some_and(|current| current >= floor)
        {
            return Ok(());
        }
        let path = self.config.retention_floor_path();
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, floor.to_rfc3339()).await?;
        fs::rename(&tmp, &path).await?;
        *self.retention_floor.write() = Some(floor);
        Ok(())
    }

    /// Bytes the store takes on disk, published as `rbe_bes_disk_size_bytes`,
    /// and every build with its end time and size, oldest first.
    async fn measure_disk(&self) -> Result<(u64, Vec<StoredBuild>)> {
        let data_dir = self.config.data_dir.clone();
        let (total, dirs) = tokio::task::spawn_blocking(move || measure_store(&data_dir))
            .await
            .map_err(join_error)??;
        if let Some(metrics) = &self.metrics {
            metrics.record_bes_disk(total);
        }
        let mut builds: Vec<_> = dirs
            .into_iter()
            .filter(|dir| self.config.is_invocation_dir(&dir.path))
            .filter_map(|dir| {
                let id = dir.path.file_name()?.to_str()?.to_string();
                let ended = self
                    .index
                    .get(&id)
                    .and_then(|b| parse_rfc3339(b.end_time.as_deref().or(b.start_time.as_deref())))
                    .or(dir.modified)?;
                Some(StoredBuild {
                    ended,
                    id,
                    bytes: dir.bytes,
                })
            })
            .collect();
        builds.sort_by(|a, b| (a.ended, &a.id).cmp(&(b.ended, &b.id)));
        Ok((total, builds))
    }

    /// Deletes every build not in memory that ended before `cutoff`, aged as
    /// [`Self::apply_retention`] says, without compacting the histories.
    async fn remove_builds_before(&self, cutoff: DateTime<Utc>) -> Result<usize> {
        let mut entries = fs::read_dir(&self.config.data_dir).await?;
        let mut removed = 0usize;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if !self.config.is_invocation_dir(&path) {
                continue;
            }
            let Some(invocation_id) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if self.invocations.contains_key(invocation_id) {
                continue;
            }
            let mut age_marker = self
                .index
                .get(invocation_id)
                .and_then(|b| parse_rfc3339(b.end_time.as_deref().or(b.start_time.as_deref())));
            if age_marker.is_none() {
                age_marker = entry
                    .metadata()
                    .await
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .map(DateTime::<Utc>::from);
            }
            let Some(when) = age_marker else {
                continue;
            };
            if when >= cutoff {
                continue;
            }
            match fs::remove_dir_all(&path).await {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            self.index.remove(invocation_id);
        }
        Ok(removed)
    }

    /// Rewrites the global and, once ready, the per-label histories to the
    /// retained builds, then rebuilds the aggregates, all under `jsonl_lock`.
    async fn compact_histories(&self) -> Result<()> {
        let retained: Arc<HashSet<String>> =
            Arc::new(self.index.iter().map(|entry| entry.key().clone()).collect());
        let _jsonl = self.lock_jsonl().await;
        let held = std::time::Instant::now();
        for path in [self.config.targets_path(), self.config.tests_path()] {
            let retained = retained.clone();
            tokio::task::spawn_blocking(move || compact_jsonl(&path, &retained))
                .await
                .map_err(join_error)??;
        }
        if self.label_index_ready.load(Ordering::Acquire) {
            for dir in [
                self.config.target_labels_dir(),
                self.config.test_labels_dir(),
            ] {
                let retained = retained.clone();
                tokio::task::spawn_blocking(move || compact_label_dir(&dir, &retained))
                    .await
                    .map_err(join_error)??;
            }
        }
        let compacted = self.reload_aggregates_locked().await;
        self.record_store("maintenance", held);
        compacted
    }

    /// Derives the target and test executions of a finished build, writes its
    /// own targets file and appends them to the histories. Returns the
    /// target executions sorted by label.
    ///
    /// Bazel reports `TargetComplete` only for requested targets; every other
    /// target the ActionCache served is recorded with status `Dependency`.
    async fn index_invocation_targets(
        &self,
        invocation_id: &str,
        events: &[Value],
        target_kinds: &HashMap<String, String>,
        summary: &BuildSummary,
        action_metrics: &HashMap<String, TargetActionMetrics>,
        cache_stats: &BTreeMap<String, TargetCacheStats>,
    ) -> Result<Vec<TargetExecution>> {
        let env_vars = extract_env_vars(events);
        let mut completed_labels: HashSet<String> = HashSet::new();
        let mut target_index: HashMap<String, usize> = HashMap::new();
        let mut targets: Vec<TargetExecution> = Vec::new();
        let mut tests: Vec<TestExecution> = Vec::new();

        for event_json in events {
            let payload = event_json.get("payload");
            let id = event_json.get("id").and_then(|v| v.as_str());

            if let (Some(payload), Some(id_str)) = (payload, id) {
                if let Some(completed) = payload.get("Completed") {
                    if let Some(label) = target_label_from_string_id(id_str) {
                        if let Some(&at) = target_index.get(&label) {
                            let failed = !completed
                                .get("success")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            if failed {
                                targets[at].status = TargetExecutionStatus::Failure;
                            }
                            continue;
                        }
                        let target_kind = target_kinds.get(&label).cloned().unwrap_or_default();
                        let metrics = action_metrics.get(&label).cloned().unwrap_or_default();
                        let mut execution = build_target_execution(
                            &label,
                            &target_kind,
                            invocation_id,
                            completed,
                            summary,
                            &metrics,
                            &env_vars,
                        );
                        if let Some(stats) = cache_stats.get(&label) {
                            execution.cache_hits = stats.hits;
                            execution.cache_misses = stats.misses;
                            execution.missed_mnemonics = stats.missed_mnemonics.clone();
                            execution.heaviest_inputs = stats.heaviest_inputs.clone();
                        }
                        completed_labels.insert(label.clone());
                        target_index.insert(label, targets.len());
                        targets.push(execution);
                    }
                }

                if let Some(result) = payload.get("TestResult") {
                    if let Some(label) = target_label_from_string_id(id_str) {
                        let mut test = build_test_execution_json(&label, invocation_id, result);
                        test.tenant.clone_from(&summary.tenant);
                        tests.push(test);
                    }
                }
            }
        }

        for (label, stats) in cache_stats {
            if completed_labels.contains(label) {
                continue;
            }
            let metrics = action_metrics.get(label).cloned().unwrap_or_default();
            targets.push(TargetExecution {
                label: label.clone(),
                target_kind: target_kinds.get(label).cloned().unwrap_or_default(),
                invocation_id: invocation_id.to_string(),
                status: TargetExecutionStatus::Dependency,
                tags: Vec::new(),
                build_start_time: summary.start_time.clone(),
                build_end_time: summary.end_time.clone(),
                build_duration_ms: summary.duration_ms,
                action_duration_ms: metrics.duration_ms,
                action_count: metrics.action_count,
                cached_actions: metrics.cached_actions,
                failed_actions: metrics.failed_actions,
                env_vars: env_vars.clone(),
                cache_hits: stats.hits,
                cache_misses: stats.misses,
                missed_mnemonics: stats.missed_mnemonics.clone(),
                heaviest_inputs: stats.heaviest_inputs.clone(),
                tenant: summary.tenant.clone(),
            });
        }

        let mut own = Vec::new();
        for execution in &targets {
            own.extend(serde_json::to_vec(execution)?);
            own.push(b'\n');
        }
        fs::write(self.config.invocation_targets_path(invocation_id), own).await?;
        let mut own_tests = Vec::new();
        for execution in &tests {
            own_tests.extend(serde_json::to_vec(execution)?);
            own_tests.push(b'\n');
        }
        fs::write(self.config.invocation_tests_path(invocation_id), own_tests).await?;
        self.append_target_executions(&targets).await?;
        self.append_test_executions(&tests).await?;
        targets.sort_by(|a, b| a.label.cmp(&b.label));
        Ok(targets)
    }

    /// The persisted summary of a build, or an empty one carrying only its id.
    async fn load_summary_from_disk(&self, invocation_id: &str) -> Result<BuildSummary> {
        let summary_path = self.config.summary_path(invocation_id);
        if summary_path.exists() {
            let content = fs::read_to_string(&summary_path).await?;
            return Ok(serde_json::from_str(&content)?);
        }
        let events_path = self.config.events_path(invocation_id);
        if !events_path.exists() {
            return Ok(BuildSummary {
                invocation_id: invocation_id.to_string(),
                ..Default::default()
            });
        }
        let id = invocation_id.to_string();
        let mut summary =
            tokio::task::spawn_blocking(move || summary_from_event_log(&events_path, &id))
                .await
                .map_err(join_error)??;
        if summary.status == BuildStatus::Interrupted {
            summary.status = BuildStatus::InProgress;
        }
        fill_duration(&mut summary);
        Ok(summary)
    }

    /// The important events of a persisted build. Each line is first decoded
    /// as an [`EventHead`]; only the lines that pass are parsed in full.
    async fn load_important_events_from_disk(&self, invocation_id: &str) -> Result<Vec<Value>> {
        let events_path = self.config.events_path(invocation_id);
        if !events_path.exists() {
            return Ok(Vec::new());
        }
        let events = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<Value>> {
            let mut out = Vec::new();
            for_each_line_upto(&events_path, None, |line| {
                let head: EventHead = serde_json::from_str(line).unwrap_or_default();
                if !is_important_head(&head) {
                    return;
                }
                let (records, _) = salvage_line::<Value>(line);
                out.extend(records.into_iter().filter(is_important_event));
            })?;
            Ok(out)
        })
        .await
        .map_err(join_error)??;
        Ok(events)
    }

    /// Every event of a persisted build.
    /// The events [`Self::index_invocation_targets`] reads, from the build's
    /// event log: completed targets, test results and the command line. The
    /// kind of each line is checked before it is parsed in full, so the
    /// progress and action events of a large build are never materialized.
    async fn load_index_events(&self, invocation_id: &str) -> Result<Vec<Value>> {
        let events_path = self.config.events_path(invocation_id);
        if !events_path.exists() {
            return Ok(Vec::new());
        }
        let events = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<Value>> {
            let mut out = Vec::new();
            for_each_line_upto(&events_path, None, |line| {
                let head: EventHead = serde_json::from_str(line).unwrap_or_default();
                if !is_index_kind(&head.kind) {
                    return;
                }
                let (records, _) = salvage_line::<Value>(line);
                out.extend(records);
            })?;
            Ok(out)
        })
        .await
        .map_err(join_error)??;
        Ok(events)
    }

    async fn load_events_from_disk(&self, invocation_id: &str) -> Result<Vec<Value>> {
        let events_path = self.config.events_path(invocation_id);
        if !events_path.exists() {
            return Ok(Vec::new());
        }
        read_records(events_path, |_: &Value| true).await
    }
}

/// Compacts every per-label history of a directory, deleting the files left
/// empty.
fn compact_label_dir(dir: &Path, retained: &HashSet<String>) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        compact_jsonl(&path, retained)?;
        if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) == 0 {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Rewrites a history file with only the records whose top-level
/// `invocation_id` is in `retained`, replacing it atomically by rename.
fn compact_jsonl(path: &Path, retained: &HashSet<String>) -> std::io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let tmp = temporary_sibling(path);
    let compacted = compact_into(&tmp, path, retained);
    if compacted.is_err() {
        std::fs::remove_file(&tmp).ok();
    }
    compacted
}

/// Writes the `retained` records of `path` to `tmp` and renames it over `path`.
fn compact_into(tmp: &Path, path: &Path, retained: &HashSet<String>) -> std::io::Result<()> {
    let mut out = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(tmp)?);
    let mut kept = 0usize;
    let mut dropped = 0usize;
    for_each_record::<Value, _>(path, |record| {
        let keep = record
            .get("invocation_id")
            .and_then(|v| v.as_str())
            .map(|id| retained.contains(id))
            .unwrap_or(false);
        if keep {
            if serde_json::to_writer(&mut out, &record).is_ok() && out.write_all(b"\n").is_ok() {
                kept += 1;
            }
        } else {
            dropped += 1;
        }
    })?;
    out.flush()?;
    drop(out);
    std::fs::rename(tmp, path)?;
    if dropped > 0 {
        debug!(
            "BES compaction of {}: kept {} records, dropped {}",
            path.display(),
            kept,
            dropped
        );
    }
    Ok(())
}

/// Whether an event changes the build's listing entry.
fn summary_changed(event: &BuildEvent) -> bool {
    matches!(
        &event.payload,
        Some(Payload::Started(_))
            | Some(Payload::Expanded(_))
            | Some(Payload::BuildMetadata(_))
            | Some(Payload::BuildMetrics(_))
            | Some(Payload::Finished(_))
    ) || event
        .id
        .as_ref()
        .is_some_and(|id| matches!(id.id, Some(build_event_id::Id::Pattern(_))))
}

/// Undoes Bazel's double encoding of build metadata.
///
/// Bazel holds argv as Latin-1 and re-encodes it as UTF-8 when serializing
/// the BEP, so `José` arrives as `JosÃ©`. A value whose characters all fit
/// in Latin-1 and whose bytes then decode as non-ASCII UTF-8 is decoded;
/// anything else is returned unchanged.
fn repair_mojibake(value: &str) -> String {
    if value.is_ascii() || value.chars().any(|c| c as u32 > 0xFF) {
        return value.to_string();
    }
    let bytes: Vec<u8> = value.chars().map(|c| c as u32 as u8).collect();
    match String::from_utf8(bytes) {
        Ok(decoded) if !decoded.is_ascii() => decoded,
        _ => value.to_string(),
    }
}

/// [`repair_mojibake`] of each of `values`.
fn repair_all(values: &[String]) -> Vec<String> {
    values.iter().map(|v| repair_mojibake(v)).collect()
}

/// The arguments of a structured command line in order: its chunks and the
/// combined form of its options, as Bazel would print them.
fn structured_args(
    command_line: &rbe_proto::build::bazel::command_line::CommandLine,
) -> Vec<String> {
    use rbe_proto::build::bazel::command_line::command_line_section::SectionType;
    command_line
        .sections
        .iter()
        .flat_map(|section| match &section.section_type {
            Some(SectionType::ChunkList(chunks)) => chunks.chunk.clone(),
            Some(SectionType::OptionList(options)) => options
                .option
                .iter()
                .map(|o| o.combined_form.clone())
                .filter(|form| !form.is_empty())
                .collect(),
            None => Vec::new(),
        })
        .map(|arg| repair_mojibake(&arg))
        .collect()
}

/// Whether a stored event is worth reading by hand: what was run, what
/// failed and how it ended.
///
/// Omits progress, file sets, configuration and workspace events, successful
/// actions and targets, and test results with [`OMITTED_TEST_STATUS`].
/// Whether an event of `kind` feeds the target and test executions indexed
/// when a build finishes.
fn is_index_kind(kind: &str) -> bool {
    matches!(kind, "TargetComplete" | "TestResult") || InputsReader::wants(kind)
}

fn is_important_event(event: &Value) -> bool {
    let kind = event.get("kind").and_then(|k| k.as_str()).unwrap_or("");
    let payload = event.get("payload");
    let succeeded = |key: &str| {
        payload
            .and_then(|p| p.get(key))
            .and_then(|p| p.get("success"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    };
    match kind {
        "Progress"
        | "NamedSetOfFiles"
        | "TargetConfigured"
        | "Configuration"
        | "ConvenienceSymlinksIdentified"
        | "Fetch"
        | "WorkspaceInfo" => false,
        "ActionExecuted" => !succeeded("ActionExecuted"),
        "TargetComplete" => !succeeded("Completed"),
        "TestResult" => {
            let status = payload
                .and_then(|p| p.get("TestResult"))
                .and_then(|p| p.get("status"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            status != OMITTED_TEST_STATUS
        }
        _ => true,
    }
}

/// Folds one BEP event into a build summary.
fn update_summary(
    summary: &mut BuildSummary,
    known_targets: &mut HashSet<String>,
    event: &BuildEvent,
) {
    let event_id = event.id.as_ref();
    if let Some(id) = event_id {
        match &id.id {
            Some(build_event_id::Id::Started(_)) => summary.status = BuildStatus::InProgress,
            Some(build_event_id::Id::Pattern(p)) => summary.pattern = p.pattern.clone(),
            _ => {}
        }
    }

    if let Some(payload) = &event.payload {
        match payload {
            Payload::Started(started) => handle_started(summary, started),
            Payload::Finished(finished) => handle_finished(summary, finished),
            Payload::Action(action) => handle_action(summary, known_targets, event_id, action),
            Payload::Completed(completed) => {
                handle_completed(summary, known_targets, event_id, completed)
            }
            Payload::BuildMetrics(metrics) => handle_build_metrics(summary, metrics),
            Payload::BuildMetadata(m) => {
                summary.metadata = m
                    .metadata
                    .iter()
                    .map(|(k, v)| (k.clone(), repair_mojibake(v)))
                    .collect()
            }
            _ => {}
        }
    }
}

/// Command, workspace and start time.
fn handle_started(summary: &mut BuildSummary, started: &BuildStarted) {
    summary.command = started.command.clone();
    summary.workspace = started.workspace_directory.clone();
    #[allow(deprecated)]
    let millis = started.start_time_millis;
    summary.start_time = match &started.start_time {
        Some(ts) => Some(prost_timestamp_to_rfc3339(ts)),
        None if millis > 0 => DateTime::from_timestamp_millis(millis).map(|dt| dt.to_rfc3339()),
        None => summary.start_time.take(),
    };
}

/// A build whose stream ended without `BuildFinished`, as when Bazel
/// aborts before building: interrupted, ending now.
fn close_unfinished(summary: &mut BuildSummary) {
    close_unfinished_at(summary, Utc::now());
}

/// The duration between the start and end times, when both are known.
fn fill_duration(summary: &mut BuildSummary) {
    if let (Some(start), Some(end)) = (
        parse_rfc3339(summary.start_time.as_deref()),
        parse_rfc3339(summary.end_time.as_deref()),
    ) {
        summary.duration_ms = (end - start).num_milliseconds().max(0) as u64;
    }
}

/// Interrupted, ending at `end`.
fn close_unfinished_at(summary: &mut BuildSummary, end: DateTime<Utc>) {
    summary.status = BuildStatus::Interrupted;
    summary.end_time = Some(end.to_rfc3339());
    if let Some(start) = parse_rfc3339(summary.start_time.as_deref()) {
        summary.duration_ms = (end - start).num_milliseconds().max(0) as u64;
    }
}

/// Final status, end time and duration; the failure detail of a failed build.
fn handle_finished(summary: &mut BuildSummary, finished: &BuildFinished) {
    let success = finished.overall_success
        || finished
            .exit_code
            .as_ref()
            .map(|ec| ec.code == 0)
            .unwrap_or(false);
    summary.status = if success {
        BuildStatus::Success
    } else {
        BuildStatus::Failure
    };
    if let Some(ts) = &finished.finish_time {
        summary.end_time = Some(prost_timestamp_to_rfc3339(ts));
    }
    if let (Some(start), Some(end)) = (&summary.start_time, &summary.end_time) {
        if let Ok(start_dt) = DateTime::parse_from_rfc3339(start) {
            if let Ok(end_dt) = DateTime::parse_from_rfc3339(end) {
                summary.duration_ms = (end_dt - start_dt).num_milliseconds() as u64;
            }
        }
    }
    if !success {
        if let Some(detail) = &finished.failure_detail {
            summary.errors.push(failure_message(detail));
        }
    }
}

/// Action totals, and the action's target in the build's target list.
fn handle_action(
    summary: &mut BuildSummary,
    known_targets: &mut HashSet<String>,
    event_id: Option<&BuildEventId>,
    action: &ActionExecuted,
) {
    summary.total_actions += 1;
    if let Some(id) = event_id {
        if let Some(build_event_id::Id::ActionCompleted(a)) = &id.id {
            if !a.label.is_empty() && known_targets.insert(a.label.clone()) {
                summary.targets.push(a.label.clone());
            }
        }
    }
    if !action.success {
        summary.failed_actions += 1;
    }
}

/// The completed target in the build's target list; its failure detail.
fn handle_completed(
    summary: &mut BuildSummary,
    known_targets: &mut HashSet<String>,
    event_id: Option<&BuildEventId>,
    completed: &TargetComplete,
) {
    if let Some(id) = event_id {
        if let Some(build_event_id::Id::TargetCompleted(t)) = &id.id {
            if !t.label.is_empty() && known_targets.insert(t.label.clone()) {
                summary.targets.push(t.label.clone());
            }
        }
    }
    if !completed.success {
        if let Some(detail) = &completed.failure_detail {
            summary.errors.push(failure_message(detail));
        }
    }
}

/// Action totals and the split between cache hits and executed spawns.
///
/// Bazel reports one `RunnerCount` per spawn strategy, named as in its
/// "N processes: ..." summary line. Cache hits are runners too, so that line
/// is the only source of the split.
fn handle_build_metrics(summary: &mut BuildSummary, metrics: &BuildMetrics) {
    let Some(action_summary) = &metrics.action_summary else {
        return;
    };
    summary.total_actions = action_summary.actions_executed.max(0) as u64;
    summary.remote_cache_hits = 0;
    summary.cached_actions = 0;
    summary.local_actions = 0;
    summary.runners.clear();
    for runner in &action_summary.runner_count {
        let count = runner.count.max(0) as u64;
        if runner.name != "total" && count > 0 {
            *summary.runners.entry(runner.name.clone()).or_default() += count;
        }
        match runner.name.as_str() {
            "total" => summary.total_actions = count,
            "internal" => {}
            "remote cache hit" => {
                summary.remote_cache_hits += count;
                summary.cached_actions += count;
            }
            name if name.ends_with(" cache hit") => summary.cached_actions += count,
            _ => summary.local_actions += count,
        }
    }
    if let Some(stats) = &action_summary.action_cache_statistics {
        summary.action_cache_hits = stats.hits.max(0) as u64;
    }
}

/// The human-readable message of a failure detail, or its debug form.
fn failure_message(detail: &rbe_proto::build::bazel::failure_details::FailureDetail) -> String {
    if detail.message.is_empty() {
        format!("{:?}", detail)
    } else {
        detail.message.clone()
    }
}

/// Where a BEP `File` lives: its URI plus the CAS digest and length, which
/// the UI turns into an `/api/blobs` link.
///
/// Bazel leaves the digest and length empty on action stdout and stderr and
/// encodes them only in the bytestream URI (`.../blobs/<hash>/<size>`); they
/// are recovered from there.
fn file_reference(file: &rbe_proto::build::bazel::build_event_stream::File) -> Value {
    use rbe_proto::build::bazel::build_event_stream::file::File as Location;
    let uri = match &file.file {
        Some(Location::Uri(uri)) => Some(uri.clone()),
        _ => None,
    };
    let (digest, length) = if file.digest.is_empty() {
        uri.as_deref()
            .and_then(blob_from_bytestream_uri)
            .unwrap_or_default()
    } else {
        (file.digest.clone(), file.length)
    };
    serde_json::json!({
        "name": file.name,
        "uri": uri,
        "digest": digest,
        "length": length,
    })
}

/// A `BuildToolLogs` entry: [`file_reference`] plus its inline contents when
/// they are short text, like Bazel's "critical path" summary.
fn build_tool_log_json(file: &rbe_proto::build::bazel::build_event_stream::File) -> Value {
    use rbe_proto::build::bazel::build_event_stream::file::File as Location;
    let mut log = file_reference(file);
    if let Some(Location::Contents(bytes)) = &file.file {
        if bytes.len() <= MAX_INLINE_TOOL_LOG {
            if let Ok(text) = std::str::from_utf8(bytes) {
                log["contents"] = Value::String(text.to_string());
            }
        }
    }
    log
}

/// The duration in Bazel's "critical path" tool log, whose first line reads
/// `Critical Path: 9.80s, Remote (...)`.
fn critical_path_of(logs: &BuildToolLogs) -> Option<Duration> {
    use rbe_proto::build::bazel::build_event_stream::file::File as Location;
    let file = logs.log.iter().find(|f| f.name == "critical path")?;
    let Some(Location::Contents(bytes)) = &file.file else {
        return None;
    };
    let text = std::str::from_utf8(bytes).ok()?;
    let seconds = text
        .strip_prefix("Critical Path: ")?
        .split(['s', ','])
        .next()?
        .parse::<f64>()
        .ok()?;
    Duration::try_from_secs_f64(seconds).ok()
}

fn command_label(summary: &BuildSummary) -> &str {
    if summary.command.is_empty() {
        "unknown"
    } else {
        &summary.command
    }
}

/// The metric label of a build's status, or `None` while it runs.
fn final_status_label(summary: &BuildSummary) -> Option<&'static str> {
    match summary.status {
        _ if is_failed_probe(summary.status, &summary.metadata) => Some("probe"),
        BuildStatus::InProgress => None,
        BuildStatus::Success => Some("success"),
        BuildStatus::Failure => Some("failure"),
        BuildStatus::Interrupted => Some("interrupted"),
    }
}

/// The SHA-256 hash and size encoded in a bytestream URI.
fn blob_from_bytestream_uri(uri: &str) -> Option<(String, i64)> {
    let rest = uri.split("/blobs/").nth(1)?;
    let mut parts = rest.split('/');
    let hash = parts.next()?;
    let size = parts.next()?.parse().ok()?;
    (hash.len() == 64).then(|| (hash.to_string(), size))
}

/// A protobuf timestamp in UTC; the current time when out of range.
pub(crate) fn prost_timestamp_to_datetime(ts: &prost_types::Timestamp) -> DateTime<Utc> {
    DateTime::from_timestamp(ts.seconds, ts.nanos as u32).unwrap_or_else(Utc::now)
}

/// [`prost_timestamp_to_datetime`] formatted as RFC 3339.
fn prost_timestamp_to_rfc3339(ts: &prost_types::Timestamp) -> String {
    prost_timestamp_to_datetime(ts).to_rfc3339()
}

/// The stored and served JSON form of a build event.
///
/// Carries the event id as a readable string, the payload kind and
/// timestamp, and the payload fields the store and the UI read. Payloads
/// with nothing to read are an empty object under their kind.
fn build_event_to_json(event: &BuildEvent) -> Value {
    let mut obj = serde_json::json!({
        "last_message": event.last_message,
    });

    if let Some(id) = &event.id {
        obj["id"] = Value::String(build_event_id_kind(id));
        obj["children"] = Value::Array(event.children.iter().map(build_event_id_to_json).collect());
    }

    if let Some(payload) = &event.payload {
        let kind = payload_kind(payload);
        obj["kind"] = Value::String(kind.clone());
        obj["timestamp"] = payload_timestamp(payload)
            .map(Value::String)
            .unwrap_or(Value::Null);
        obj["payload"] = match payload {
            Payload::Progress(p) => serde_json::json!({
                "Progress": {
                    "stdout": p.stdout,
                    "stderr": p.stderr,
                }
            }),
            Payload::Aborted(a) => serde_json::json!({
                "Aborted": {
                    "reason": a.reason,
                    "description": a.description,
                }
            }),
            Payload::Started(s) => serde_json::json!({
                "Started": {
                    "uuid": s.uuid,
                    "command": s.command,
                    "workspace_directory": s.workspace_directory,
                    "working_directory": s.working_directory,
                    "build_tool_version": s.build_tool_version,
                    "start_time": s.start_time.as_ref().map(prost_timestamp_to_rfc3339),
                }
            }),
            Payload::Expanded(_) => serde_json::json!({"Expanded": {}}),
            Payload::Action(a) => serde_json::json!({
                "ActionExecuted": {
                    "success": a.success,
                    "type": a.r#type,
                    "exit_code": a.exit_code,
                    "label": a.label,
                    "start_time": a.start_time.as_ref().map(prost_timestamp_to_rfc3339),
                    "end_time": a.end_time.as_ref().map(prost_timestamp_to_rfc3339),
                    "stdout": a.stdout.as_ref().map(file_reference),
                    "stderr": a.stderr.as_ref().map(file_reference),
                }
            }),
            Payload::Completed(c) => serde_json::json!({
                "Completed": {
                    "success": c.success,
                    "tag": c.tag,
                }
            }),
            Payload::TestSummary(ts) => serde_json::json!({
                "TestSummary": {
                    "overall_status": ts.overall_status,
                    "total_run_count": ts.total_run_count,
                    "total_num_cached": ts.total_num_cached,
                }
            }),
            Payload::TestResult(tr) => serde_json::json!({
                "TestResult": {
                    "status": tr.status,
                    "cached_locally": tr.cached_locally,
                    "cached_remotely": tr.execution_info.as_ref().map(|i| i.cached_remotely),
                    "start_time": test_attempt_start(tr),
                    "duration_ms": test_attempt_duration_ms(tr),
                }
            }),
            Payload::Finished(f) => serde_json::json!({
                "Finished": {
                    "overall_success": f.overall_success,
                    "exit_code": f.exit_code.as_ref().map(|ec| ec.code),
                    "finish_time": f.finish_time.as_ref().map(prost_timestamp_to_rfc3339),
                }
            }),
            Payload::BuildMetrics(m) => serde_json::json!({
                "BuildMetrics": {
                    "remote_cache_hits": m.action_summary.as_ref().map(|a| a.remote_cache_hits),
                    "actions_executed": m.action_summary.as_ref().map(|a| a.actions_executed),
                }
            }),
            Payload::WorkspaceInfo(w) => serde_json::json!({
                "WorkspaceInfo": {
                    "local_exec_root": w.local_exec_root,
                }
            }),
            Payload::BuildMetadata(m) => serde_json::json!({
                "BuildMetadata": {
                    "metadata": m.metadata.iter()
                        .map(|(k, v)| (k.clone(), repair_mojibake(v)))
                        .collect::<HashMap<_, _>>(),
                }
            }),
            Payload::Configuration(c) => serde_json::json!({
                "Configuration": {
                    "mnemonic": c.mnemonic,
                    "platform_name": c.platform_name,
                    "cpu": c.cpu,
                }
            }),
            Payload::Configured(c) => serde_json::json!({
                "Configured": {
                    "target_kind": c.target_kind,
                }
            }),
            Payload::NamedSetOfFiles(_) => serde_json::json!({"NamedSetOfFiles": {}}),
            Payload::UnstructuredCommandLine(u) => serde_json::json!({
                "UnstructuredCommandLine": {
                    "args": repair_all(&u.args),
                }
            }),
            Payload::OptionsParsed(o) => serde_json::json!({
                "OptionsParsed": {
                    "cmd_line": repair_all(&o.cmd_line),
                    "explicit_cmd_line": repair_all(&o.explicit_cmd_line),
                    "startup_options": repair_all(&o.startup_options),
                    "explicit_startup_options": repair_all(&o.explicit_startup_options),
                }
            }),
            Payload::WorkspaceStatus(w) => serde_json::json!({
                "WorkspaceStatus": {
                    "item": w.item.iter().map(|i| serde_json::json!({
                        "key": i.key,
                        "value": i.value,
                    })).collect::<Vec<_>>(),
                }
            }),
            Payload::StructuredCommandLine(cl) => serde_json::json!({
                "StructuredCommandLine": {
                    "command_line_label": cl.command_line_label,
                    "args": structured_args(cl),
                }
            }),
            Payload::BuildToolLogs(logs) => serde_json::json!({
                "BuildToolLogs": {
                    "log": logs.log.iter().map(build_tool_log_json).collect::<Vec<_>>(),
                }
            }),
            Payload::TargetSummary(_) => serde_json::json!({"TargetSummary": {}}),
            Payload::ConvenienceSymlinksIdentified(_) => {
                serde_json::json!({"ConvenienceSymlinksIdentified": {}})
            }
            Payload::ExecRequest(_) => serde_json::json!({"ExecRequest": {}}),
            Payload::TestProgress(_) => serde_json::json!({"TestProgress": {}}),
            Payload::Fetch(f) => serde_json::json!({"Fetch": {"success": f.success}}),
        };
    }

    super::redact::event(&mut obj);
    obj
}

/// The `kind` of a stored event: the BEP message name of its payload.
fn payload_kind(payload: &Payload) -> String {
    match payload {
        Payload::Progress(_) => "Progress".to_string(),
        Payload::Aborted(_) => "Aborted".to_string(),
        Payload::Started(_) => "BuildStarted".to_string(),
        Payload::Expanded(_) => "PatternExpanded".to_string(),
        Payload::Action(_) => "ActionExecuted".to_string(),
        Payload::Completed(_) => "TargetComplete".to_string(),
        Payload::TestSummary(_) => "TestSummary".to_string(),
        Payload::TestResult(_) => "TestResult".to_string(),
        Payload::UnstructuredCommandLine(_) => "UnstructuredCommandLine".to_string(),
        Payload::OptionsParsed(_) => "OptionsParsed".to_string(),
        Payload::Finished(_) => "BuildFinished".to_string(),
        Payload::NamedSetOfFiles(_) => "NamedSetOfFiles".to_string(),
        Payload::WorkspaceStatus(_) => "WorkspaceStatus".to_string(),
        Payload::Configuration(_) => "Configuration".to_string(),
        Payload::Configured(_) => "TargetConfigured".to_string(),
        Payload::BuildToolLogs(_) => "BuildToolLogs".to_string(),
        Payload::BuildMetrics(_) => "BuildMetrics".to_string(),
        Payload::WorkspaceInfo(_) => "WorkspaceInfo".to_string(),
        Payload::BuildMetadata(_) => "BuildMetadata".to_string(),
        Payload::TargetSummary(_) => "TargetSummary".to_string(),
        Payload::ConvenienceSymlinksIdentified(_) => "ConvenienceSymlinksIdentified".to_string(),
        Payload::ExecRequest(_) => "ExecRequest".to_string(),
        Payload::TestProgress(_) => "TestProgress".to_string(),
        Payload::Fetch(_) => "Fetch".to_string(),
        Payload::StructuredCommandLine(_) => "StructuredCommandLine".to_string(),
    }
}

/// The time a payload refers to, for the payloads that carry one.
fn payload_timestamp(payload: &Payload) -> Option<String> {
    match payload {
        Payload::Started(s) => s.start_time.as_ref().map(prost_timestamp_to_rfc3339),
        Payload::Action(a) => a.start_time.as_ref().map(prost_timestamp_to_rfc3339),
        Payload::Finished(f) => f.finish_time.as_ref().map(prost_timestamp_to_rfc3339),
        Payload::TestResult(t) => t
            .test_attempt_start
            .as_ref()
            .map(prost_timestamp_to_rfc3339),
        Payload::TestSummary(t) => t.first_start_time.as_ref().map(prost_timestamp_to_rfc3339),
        _ => None,
    }
}

/// A readable form of an event id: its kind, followed by `:<label>` or
/// `:<patterns>` for ids that carry one.
fn build_event_id_kind(id: &BuildEventId) -> String {
    if let Some(inner) = &id.id {
        match inner {
            build_event_id::Id::Unknown(_) => "Unknown".to_string(),
            build_event_id::Id::Progress(_) => "Progress".to_string(),
            build_event_id::Id::Started(_) => "BuildStarted".to_string(),
            build_event_id::Id::BuildFinished(_) => "BuildFinished".to_string(),
            build_event_id::Id::ActionCompleted(a) => format!("ActionCompleted:{}", a.label),
            build_event_id::Id::TargetCompleted(t) if !t.aspect.is_empty() => {
                format!("AspectCompleted:{}:{}", t.label, t.aspect)
            }
            build_event_id::Id::TargetCompleted(t) => format!("TargetCompleted:{}", t.label),
            build_event_id::Id::TestResult(t) => format!("TestResult:{}", t.label),
            build_event_id::Id::TestSummary(t) => format!("TestSummary:{}", t.label),
            build_event_id::Id::Pattern(p) => format!("Pattern:{}", p.pattern.join(",")),
            build_event_id::Id::PatternSkipped(p) => {
                format!("PatternSkipped:{}", p.pattern.join(","))
            }
            build_event_id::Id::TargetConfigured(t) => format!("TargetConfigured:{}", t.label),
            build_event_id::Id::Configuration(_) => "Configuration".to_string(),
            build_event_id::Id::NamedSet(_) => "NamedSetOfFiles".to_string(),
            build_event_id::Id::WorkspaceStatus(_) => "WorkspaceStatus".to_string(),
            build_event_id::Id::OptionsParsed(_) => "OptionsParsed".to_string(),
            build_event_id::Id::BuildMetadata(_) => "BuildMetadata".to_string(),
            build_event_id::Id::UnstructuredCommandLine(_) => "UnstructuredCommandLine".to_string(),
            build_event_id::Id::StructuredCommandLine(_) => "StructuredCommandLine".to_string(),
            build_event_id::Id::BuildToolLogs(_) => "BuildToolLogs".to_string(),
            build_event_id::Id::BuildMetrics(_) => "BuildMetrics".to_string(),
            build_event_id::Id::Fetch(_) => "Fetch".to_string(),
            build_event_id::Id::TargetSummary(_) => "TargetSummary".to_string(),
            build_event_id::Id::ConvenienceSymlinksIdentified(_) => {
                "ConvenienceSymlinksIdentified".to_string()
            }
            build_event_id::Id::ExecRequest(_) => "ExecRequest".to_string(),
            build_event_id::Id::TestProgress(_) => "TestProgress".to_string(),
            build_event_id::Id::ConfiguredLabel(_) => "ConfiguredLabel".to_string(),
            build_event_id::Id::UnconfiguredLabel(_) => "UnconfiguredLabel".to_string(),
            other => format!("{:?}", other),
        }
    } else {
        "Unknown".to_string()
    }
}

/// The target label of a target or test event id. `None` for the
/// completion of an aspect applied to a target, which is not a run of it.
fn target_label_from_id(id: &BuildEventId) -> Option<String> {
    id.id.as_ref().and_then(|inner| match inner {
        build_event_id::Id::TargetCompleted(t) if !t.aspect.is_empty() => None,
        build_event_id::Id::TargetCompleted(t) => Some(t.label.clone()),
        build_event_id::Id::TargetConfigured(t) => Some(t.label.clone()),
        build_event_id::Id::TestResult(t) => Some(t.label.clone()),
        build_event_id::Id::TestSummary(t) => Some(t.label.clone()),
        _ => None,
    })
}

/// The execution record of a requested target from its `TargetComplete`
/// payload, the build's summary and its action totals.
fn build_target_execution(
    label: &str,
    target_kind: &str,
    invocation_id: &str,
    completed: &Value,
    summary: &BuildSummary,
    metrics: &TargetActionMetrics,
    env_vars: &HashMap<String, String>,
) -> TargetExecution {
    let success = completed
        .get("success")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let status = if success {
        TargetExecutionStatus::Success
    } else {
        TargetExecutionStatus::Failure
    };
    let tags = completed
        .get("tag")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    TargetExecution {
        label: label.to_string(),
        target_kind: target_kind.to_string(),
        invocation_id: invocation_id.to_string(),
        status,
        tags,
        build_start_time: summary.start_time.clone(),
        build_end_time: summary.end_time.clone(),
        build_duration_ms: summary.duration_ms,
        action_duration_ms: metrics.duration_ms,
        action_count: metrics.action_count,
        cached_actions: metrics.cached_actions,
        failed_actions: metrics.failed_actions,
        env_vars: env_vars.clone(),
        cache_hits: 0,
        cache_misses: 0,
        missed_mnemonics: BTreeMap::new(),
        heaviest_inputs: None,
        tenant: summary.tenant.clone(),
    }
}

/// The execution record of a test from its stored `TestResult` payload.
fn build_test_execution_json(label: &str, invocation_id: &str, result: &Value) -> TestExecution {
    let status = test_status_name(result.get("status"));
    let start_time = result
        .get("start_time")
        .and_then(|v| v.as_str())
        .map(String::from);
    let duration_ms = result
        .get("duration_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let end_time = parse_rfc3339(start_time.as_deref())
        .map(|start| (start + chrono::Duration::milliseconds(duration_ms as i64)).to_rfc3339());
    let cached_locally = result
        .get("cached_locally")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let cached_remotely = result
        .get("cached_remotely")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    TestExecution {
        label: label.to_string(),
        invocation_id: invocation_id.to_string(),
        status,
        cached_locally,
        cached_remotely,
        start_time,
        end_time,
        duration_ms,
        tenant: String::new(),
    }
}

/// The `TestStatus` name (`PASSED`, `FAILED`...) of a stored status, which
/// the event log holds as the enum's number; a name is taken as is.
fn test_status_name(status: Option<&Value>) -> String {
    match status {
        Some(Value::String(name)) => name.clone(),
        Some(value) => value
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .and_then(|n| TestStatus::try_from(n).ok())
            .unwrap_or(TestStatus::NoStatus)
            .as_str_name()
            .to_string(),
        None => TestStatus::NoStatus.as_str_name().to_string(),
    }
}

/// When a test attempt started, from the timestamp or the deprecated
/// milliseconds Bazel versions before it set.
fn test_attempt_start(tr: &TestResult) -> Option<String> {
    if let Some(ts) = &tr.test_attempt_start {
        return Some(prost_timestamp_to_rfc3339(ts));
    }
    #[allow(deprecated)]
    let millis = tr.test_attempt_start_millis_epoch;
    (millis > 0)
        .then(|| DateTime::from_timestamp_millis(millis))
        .flatten()
        .map(|dt| dt.to_rfc3339())
}

/// How long a test attempt ran, in milliseconds.
fn test_attempt_duration_ms(tr: &TestResult) -> u64 {
    if let Some(d) = &tr.test_attempt_duration {
        return (d.seconds.max(0) as u64) * 1000 + (d.nanos.max(0) as u64) / 1_000_000;
    }
    #[allow(deprecated)]
    let millis = tr.test_attempt_duration_millis;
    millis.max(0) as u64
}

/// The target label of a stored target or test event id, the inverse of
/// [`build_event_id_kind`] for those ids.
fn target_label_from_string_id(id: &str) -> Option<String> {
    [
        "TargetCompleted:",
        "TargetConfigured:",
        "TestResult:",
        "TestSummary:",
    ]
    .iter()
    .find_map(|prefix| id.strip_prefix(prefix))
    .map(str::to_string)
}

/// The environment a build passed to its actions, tests and repository
/// rules: every `--action_env`, `--test_env` and `--repo_env` of its command
/// line, with an inherited variable (`--action_env=NAME`) resolved from the
/// client environment Bazel reports as `--client_env`.
fn extract_env_vars(events: &[Value]) -> HashMap<String, String> {
    let mut client_env = HashMap::new();
    let mut explicit_env = HashMap::new();

    fn extract_from_arg<'a>(s: &'a str, prefix: &str) -> Option<(&'a str, Option<&'a str>)> {
        let rest = s.rsplit_once(prefix).map(|(_, r)| r)?;
        Some(match rest.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (rest, None),
        })
    }

    let mut reader = InputsReader::default();
    for event in events {
        reader.absorb(event);
    }
    let args = reader.finish().command_line;
    for s in &args {
        if let Some((key, Some(value))) = extract_from_arg(s, "--client_env=") {
            client_env.insert(key.to_string(), value.to_string());
        }
    }
    for s in &args {
        for prefix in ["--action_env=", "--test_env=", "--repo_env="] {
            if let Some((key, value)) = extract_from_arg(s, prefix) {
                let value = value
                    .map(|v| v.to_string())
                    .or_else(|| client_env.get(key).cloned())
                    .unwrap_or_default();
                explicit_env.insert(key.to_string(), value);
            }
        }
    }
    explicit_env
}

/// Folds one executed action into its target's action totals. An action
/// counts as cached when its `SpawnExec` strategy detail reports a cache hit.
fn update_action_metrics(
    metrics: &mut HashMap<String, TargetActionMetrics>,
    action: &ActionExecuted,
    build_start: Option<DateTime<Utc>>,
) {
    let Some(label) = target_label_from_action_id(action) else {
        return;
    };

    let success = action.success;
    let start = action.start_time.as_ref().map(prost_timestamp_to_datetime);
    let end = action.end_time.as_ref().map(prost_timestamp_to_datetime);
    let duration_ms = action_duration_ms(start, end, build_start);

    let is_cached = action
        .strategy_details
        .iter()
        .filter(|any| any.type_url.ends_with("SpawnExec"))
        .find_map(|any| SpawnExec::decode(&*any.value).ok())
        .map(|spawn| spawn.cache_hit)
        .unwrap_or(false);

    let entry = metrics.entry(label).or_default();
    entry.action_count += 1;
    entry.duration_ms += duration_ms;
    if is_cached {
        entry.cached_actions += 1;
    }
    if !success {
        entry.failed_actions += 1;
    }
}

/// The label of the target an action belongs to, from the deprecated
/// `ActionExecuted.label`, which Bazel still populates; `None` when empty.
fn target_label_from_action_id(action: &ActionExecuted) -> Option<String> {
    (!action.label.is_empty()).then(|| action.label.clone())
}

/// The structured JSON form of an event id, as listed in `children`.
fn build_event_id_to_json(id: &BuildEventId) -> Value {
    let mut obj = serde_json::json!({});
    if let Some(inner) = &id.id {
        match inner {
            build_event_id::Id::Unknown(u) => {
                obj["unknown"] = Value::String(u.details.clone());
            }
            build_event_id::Id::Progress(p) => {
                obj["progress"] = serde_json::json!({ "opaque_count": p.opaque_count });
            }
            build_event_id::Id::Started(_) => {
                obj["started"] = Value::Object(Default::default());
            }
            build_event_id::Id::BuildFinished(_) => {
                obj["build_finished"] = Value::Object(Default::default());
            }
            build_event_id::Id::ActionCompleted(a) => {
                obj["action_completed"] = serde_json::json!({
                    "label": a.label,
                    "primary_output": a.primary_output,
                });
            }
            build_event_id::Id::TargetCompleted(t) => {
                obj["target_completed"] = serde_json::json!({ "label": t.label });
            }
            build_event_id::Id::TestResult(t) => {
                obj["test_result"] = serde_json::json!({ "label": t.label });
            }
            build_event_id::Id::TestSummary(t) => {
                obj["test_summary"] = serde_json::json!({ "label": t.label });
            }
            build_event_id::Id::Pattern(p) => {
                obj["pattern"] =
                    Value::Array(p.pattern.iter().cloned().map(Value::String).collect());
            }
            build_event_id::Id::PatternSkipped(p) => {
                obj["pattern_skipped"] =
                    Value::Array(p.pattern.iter().cloned().map(Value::String).collect());
            }
            _ => {
                obj["other"] = Value::String(format!("{:?}", inner));
            }
        }
    }
    obj
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_critical_path_is_read_from_bazels_tool_log() {
        use rbe_proto::build::bazel::build_event_stream::{file::File as Location, File};
        let log = |name: &str, text: &str| File {
            name: name.to_string(),
            file: Some(Location::Contents(text.as_bytes().to_vec())),
            ..Default::default()
        };
        let logs = BuildToolLogs {
            log: vec![
                log("elapsed time", "19.250000"),
                log(
                    "critical path",
                    "Critical Path: 9.80s, Remote (99.94% of the time): [queue: 81.17%]\n  0.00s runfiles",
                ),
            ],
        };
        assert_eq!(critical_path_of(&logs), Some(Duration::from_millis(9800)));
        assert_eq!(critical_path_of(&BuildToolLogs::default()), None);
    }
    use prost::Message;
    use rbe_proto::build::bazel::build_event_stream::build_metrics::action_summary::RunnerCount;
    use rbe_proto::build::bazel::build_event_stream::build_metrics::ActionSummary;

    fn runner(name: &str, count: i32) -> RunnerCount {
        RunnerCount {
            name: name.to_string(),
            count,
            exec_kind: String::new(),
        }
    }

    #[test]
    fn decodes_build_metrics_emitted_by_bazel_8_7_0() {
        let bytes = include_bytes!("testdata/bazel_8_7_0_build_metrics.bin");
        let event = BuildEvent::decode(bytes.as_slice()).expect("BuildMetrics event must decode");
        let Some(Payload::BuildMetrics(metrics)) = event.payload else {
            panic!("fixture is not a BuildMetrics event");
        };
        let action_summary = metrics.action_summary.expect("action_summary present");
        assert_eq!(action_summary.actions_executed, 1);
        assert!(action_summary.action_cache_statistics.is_some());
        assert!(action_summary
            .runner_count
            .iter()
            .any(|r| r.name == "internal" && r.count == 1));
    }

    #[tokio::test]
    async fn running_builds_count_actions_from_the_action_cache() {
        let temp = tempfile::TempDir::new().unwrap();
        let bus = LiveBus::new();
        let log = Arc::new(ActionCacheLog::new());
        let storage = storage_in(temp.path())
            .await
            .with_live_bus(bus.clone())
            .with_action_cache_log(log.clone());
        storage
            .store_event("live", started("live", "2026-10-02T10:00:00Z"))
            .await
            .unwrap();
        for hit in [true, true, true, false] {
            log.record("live", "//a:lib", "CppCompile", hit).await;
        }
        let mut updates = bus.subscribe();

        storage.refresh_live_counters().await;
        let build = storage.get_build("live").await.unwrap().unwrap();
        assert_eq!(
            (
                build.total_actions,
                build.cached_actions,
                build.local_actions
            ),
            (4, 3, 1)
        );
        match updates.try_recv().unwrap() {
            LiveEvent::BuildUpdated { build } => assert_eq!(build.total_actions, 4),
            other => panic!("expected BuildUpdated, got {other:?}"),
        }
        storage.refresh_live_counters().await;
        assert!(
            updates.try_recv().is_err(),
            "unchanged counts are not republished"
        );

        storage
            .store_event(
                "live",
                BuildEvent {
                    payload: Some(Payload::BuildMetrics(BuildMetrics {
                        action_summary: Some(ActionSummary {
                            runner_count: vec![runner("total", 10), runner("remote cache hit", 7)],
                            ..Default::default()
                        }),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        log.record("live", "//a:lib", "CppCompile", false).await;
        storage.refresh_live_counters().await;
        let build = storage.get_build("live").await.unwrap().unwrap();
        assert_eq!((build.total_actions, build.cached_actions), (10, 7));
    }

    #[tokio::test]
    async fn a_target_runs_once_per_build_whatever_its_configurations_and_aspects() {
        use rbe_proto::build::bazel::build_event_stream::build_event_id::TargetCompletedId;
        let completed = |config: &str, aspect: &str, success: bool| {
            BuildEvent {
            id: Some(BuildEventId {
                id: Some(build_event_id::Id::TargetCompleted(TargetCompletedId {
                    label: "//a:lib".to_string(),
                    configuration: Some(
                        rbe_proto::build::bazel::build_event_stream::build_event_id::ConfigurationId {
                            id: config.to_string(),
                        },
                    ),
                    aspect: aspect.to_string(),
                })),
            }),
            payload: Some(Payload::Completed(TargetComplete {
                success,
                ..Default::default()
            })),
            ..Default::default()
        }
        };
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        storage
            .store_event("multi", started("multi", "2026-10-02T10:00:00Z"))
            .await
            .unwrap();
        for event in [
            completed("arm64", "", true),
            completed("amd64", "", false),
            completed("arm64", "//tools/lint:ruff.bzl%ruff", true),
            completed("arm64", "//tools/lint:pruner.bzl%pruner", true),
        ] {
            storage.store_event("multi", event).await.unwrap();
        }
        storage
            .store_event("multi", finished(false, "2026-10-02T10:01:00Z"))
            .await
            .unwrap();
        storage.store_event("multi", last_message()).await.unwrap();

        let targets = storage.get_build_targets("multi").await.unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].status, TargetExecutionStatus::Failure);
        assert_eq!(
            storage.get_target_history("//a:lib").await.unwrap().len(),
            1
        );
    }

    #[test]
    fn runner_counts_split_cache_hits_from_executed_spawns() {
        let mut summary = BuildSummary::default();
        let metrics = BuildMetrics {
            action_summary: Some(ActionSummary {
                runner_count: vec![
                    runner("total", 66507),
                    runner("remote cache hit", 34809),
                    runner("internal", 31399),
                    runner("linux-sandbox", 298),
                    runner("local", 1),
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        handle_build_metrics(&mut summary, &metrics);
        assert_eq!(summary.total_actions, 66507);
        assert_eq!(summary.remote_cache_hits, 34809);
        assert_eq!(summary.cached_actions, 34809);
        assert_eq!(summary.local_actions, 299);
    }

    #[test]
    fn the_runner_split_keeps_rbe_workers_apart_from_the_bazel_host() {
        let mut summary = BuildSummary::default();
        let metrics = BuildMetrics {
            action_summary: Some(ActionSummary {
                runner_count: vec![
                    runner("total", 77236),
                    runner("internal", 45470),
                    runner("linux-sandbox", 5),
                    runner("local", 17),
                    runner("remote", 31744),
                    runner("worker", 0),
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        handle_build_metrics(&mut summary, &metrics);
        assert_eq!(
            summary.runners,
            BTreeMap::from([
                ("internal".to_string(), 45470),
                ("linux-sandbox".to_string(), 5),
                ("local".to_string(), 17),
                ("remote".to_string(), 31744),
            ])
        );
        assert_eq!(summary.total_actions, 77236);
        assert_eq!(summary.local_actions, 5 + 17 + 31744);
    }

    #[test]
    fn pattern_and_metadata_land_in_the_summary() {
        use rbe_proto::build::bazel::build_event_stream::{
            build_event_id::PatternExpandedId, BuildMetadata as ProtoBuildMetadata,
        };
        let mut summary = BuildSummary::default();
        let mut known = HashSet::new();
        let pattern = BuildEvent {
            id: Some(BuildEventId {
                id: Some(build_event_id::Id::Pattern(PatternExpandedId {
                    pattern: vec!["//...".to_string()],
                })),
            }),
            ..Default::default()
        };
        let metadata = BuildEvent {
            payload: Some(Payload::BuildMetadata(ProtoBuildMetadata {
                metadata: [("USER".to_string(), "alice".to_string())]
                    .into_iter()
                    .collect(),
            })),
            ..Default::default()
        };
        update_summary(&mut summary, &mut known, &pattern);
        update_summary(&mut summary, &mut known, &metadata);
        assert_eq!(summary.pattern, vec!["//...".to_string()]);
        assert_eq!(
            summary.metadata.get("USER").map(String::as_str),
            Some("alice")
        );
    }

    #[test]
    fn bytestream_uris_yield_the_blob_digest() {
        assert_eq!(
            blob_from_bytestream_uri(&format!(
                "bytestream://rbe-cache:9094/blobs/{}/30",
                "4c".repeat(32)
            )),
            Some(("4c".repeat(32), 30))
        );
        assert_eq!(blob_from_bytestream_uri("file:///tmp/stderr"), None);
    }

    #[test]
    fn double_encoded_metadata_is_repaired_and_clean_text_kept() {
        assert_eq!(repair_mojibake("JosÃ© PÃ©rez"), "José Pérez");
        assert_eq!(repair_mojibake("José Pérez"), "José Pérez");
        assert_eq!(repair_mojibake("alice"), "alice");
        assert_eq!(
            repair_mojibake("fix: añadir métricas"),
            "fix: añadir métricas"
        );
    }

    #[test]
    fn action_events_only_count_totals_and_failures() {
        let mut summary = BuildSummary::default();
        let mut known = HashSet::new();
        let ok = ActionExecuted {
            success: true,
            ..Default::default()
        };
        let failed = ActionExecuted {
            success: false,
            ..Default::default()
        };
        handle_action(&mut summary, &mut known, None, &ok);
        handle_action(&mut summary, &mut known, None, &failed);
        assert_eq!(summary.total_actions, 2);
        assert_eq!(summary.failed_actions, 1);
        assert_eq!(summary.cached_actions, 0);
        assert_eq!(summary.local_actions, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_append_during_a_reload_neither_waits_for_it_nor_counts_twice() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        let records = 400_000;
        {
            let mut data = String::new();
            for i in 0..records {
                let label = format!("//pkg:t{}", i % 18_000);
                data.push_str(&serde_json::to_string(&execution_for(&label, "old")).unwrap());
                data.push('\n');
            }
            std::fs::write(storage.config.targets_path(), data).unwrap();
        }
        let reload = {
            let storage = storage.clone();
            tokio::spawn(async move {
                let started = std::time::Instant::now();
                storage.reload_aggregates().await.unwrap();
                started.elapsed()
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let asked = std::time::Instant::now();
        storage
            .append_target_execution(&execution_for("//pkg:t0", "new"))
            .await
            .unwrap();
        let waited = asked.elapsed();
        let reloaded = reload.await.unwrap();
        assert!(
            waited < reloaded / 4,
            "the append waited {waited:?} of a {reloaded:?} reload"
        );
        let counted: usize = storage.target_stats.iter().map(|e| e.value().total).sum();
        assert_eq!(counted, records + 1);
        let t0_before = (records - 1) / 18_000 + 1;
        assert_eq!(
            storage.target_stats.get("//pkg:t0").unwrap().total,
            t0_before + 1
        );
    }

    #[tokio::test]
    async fn a_persisted_summary_leaves_no_temporary_file() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        storage
            .store_event("done", started("done", "2030-01-02T10:00:00Z"))
            .await
            .unwrap();
        storage
            .store_event("done", finished(true, "2030-01-02T10:01:00Z"))
            .await
            .unwrap();
        let files: Vec<String> = std::fs::read_dir(temp.path().join("done"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(files.contains(&"summary.json".to_string()), "{files:?}");
        assert!(!files.iter().any(|f| f.ends_with(".tmp")), "{files:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_saves_of_one_profile_all_succeed_and_leave_no_temporary_file() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        std::fs::create_dir(temp.path().join("done")).unwrap();
        let profiles: Vec<BuildProfile> = (1..=64)
            .map(|n| BuildProfile {
                total_ms: n as f64,
                ..Default::default()
            })
            .collect();

        let saves: Vec<_> = profiles
            .iter()
            .map(|profile| {
                let (storage, profile) = (storage.clone(), profile.clone());
                tokio::spawn(async move { storage.save_profile("done", &profile).await })
            })
            .collect();
        for save in saves {
            save.await.unwrap().unwrap();
        }

        let saved = storage.get_saved_profile("done").await.unwrap().unwrap();
        assert!(profiles.contains(&saved));
        let files: Vec<String> = std::fs::read_dir(temp.path().join("done"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files, vec!["profile.json".to_string()]);
    }

    #[tokio::test]
    async fn a_failed_write_leaves_no_temporary_file() {
        let temp = tempfile::TempDir::new().unwrap();
        let taken = temp.path().join("taken.json");
        std::fs::create_dir(&taken).unwrap();

        assert!(write_records_atomically_json(&taken, &1).await.is_err());
        assert!(write_records_atomically(&taken, &[1]).await.is_err());

        let files: Vec<_> = std::fs::read_dir(temp.path()).unwrap().collect();
        assert_eq!(files.len(), 1, "{files:?}");
    }

    #[tokio::test]
    async fn a_label_history_is_served_before_the_aggregates_load() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut line = serde_json::to_vec(&execution_for("//pkg:old", "before")).unwrap();
        line.push(b'\n');
        std::fs::write(temp.path().join("targets.jsonl"), line).unwrap();
        let storage = BesStorage::new(BesConfig {
            data_dir: temp.path().to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(!storage.history_loaded());
        assert_eq!(
            storage.get_target_history("//pkg:old").await.unwrap().len(),
            1
        );

        storage.warm_up().await.unwrap();
        assert!(storage.history_loaded());
        assert!(storage
            .get_target_history("//pkg:other")
            .await
            .unwrap()
            .is_empty());
    }

    fn execution_for(label: &str, invocation_id: &str) -> TargetExecution {
        TargetExecution {
            label: label.to_string(),
            target_kind: "rust_library".to_string(),
            invocation_id: invocation_id.to_string(),
            status: TargetExecutionStatus::Success,
            tags: vec![],
            build_start_time: None,
            build_end_time: None,
            build_duration_ms: 1,
            action_duration_ms: 1,
            action_count: 1,
            cached_actions: 0,
            failed_actions: 0,
            env_vars: HashMap::new(),
            cache_hits: 0,
            cache_misses: 0,
            missed_mnemonics: BTreeMap::new(),
            heaviest_inputs: None,
            tenant: String::new(),
        }
    }

    #[tokio::test]
    async fn a_batch_of_executions_writes_what_one_by_one_appends_write() {
        let (one, batch) = (
            tempfile::TempDir::new().unwrap(),
            tempfile::TempDir::new().unwrap(),
        );
        let (by_one, at_once) = (storage_in(one.path()).await, storage_in(batch.path()).await);
        let mut targets: Vec<TargetExecution> = [("//a:x", "i1"), ("//b:y", "i1"), ("//a:x", "i2")]
            .iter()
            .map(|(label, id)| execution_for(label, id))
            .collect();
        targets[1].tenant = "acme".to_string();
        let tests: Vec<TestExecution> = ["//t:z", "//t:w", "//t:z"]
            .iter()
            .enumerate()
            .map(|(i, label)| TestExecution {
                label: label.to_string(),
                invocation_id: format!("i{i}"),
                status: "PASSED".to_string(),
                cached_locally: false,
                cached_remotely: false,
                start_time: None,
                end_time: None,
                duration_ms: i as u64,
                tenant: String::new(),
            })
            .collect();
        for execution in &targets {
            by_one.append_target_execution(execution).await.unwrap();
        }
        for execution in &tests {
            by_one.append_test_execution(execution).await.unwrap();
        }
        at_once.append_target_executions(&targets).await.unwrap();
        at_once.append_test_executions(&tests).await.unwrap();

        let files = |storage: &BesStorage| -> Vec<Vec<u8>> {
            let config = &storage.config;
            [
                config.targets_path(),
                config.tests_path(),
                config.target_label_path("//a:x"),
                config.target_label_path("//b:y"),
                config.test_label_path("//t:z"),
                config.test_label_path("//t:w"),
            ]
            .iter()
            .map(|path| std::fs::read(path).unwrap())
            .collect()
        };
        assert_eq!(files(&at_once), files(&by_one));
        assert_eq!(
            files(&at_once)[2].iter().filter(|b| **b == b'\n').count(),
            2,
            "a label file holds each of its executions once"
        );
        let summary = |storage: BesStorage| async move {
            let targets: Vec<_> = storage
                .list_targets_where(|_| true)
                .await
                .unwrap()
                .into_iter()
                .map(|t| (t.tenant, t.label, t.total_executions))
                .collect();
            let tests: Vec<_> = storage
                .list_tests()
                .await
                .unwrap()
                .into_iter()
                .map(|t| (t.label, t.total_runs))
                .collect();
            (targets, tests)
        };
        assert_eq!(summary(at_once).await, summary(by_one.clone()).await);
        assert!(by_one.append_target_executions(&[]).await.is_ok());
    }

    #[tokio::test]
    async fn each_tenant_has_its_own_aggregate_of_a_label_and_keeps_it_on_reload() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        for (tenant, id) in [("acme", "a1"), ("acme", "a2"), ("globex", "g1")] {
            let mut execution = execution_for("//pkg:lib", id);
            execution.tenant = tenant.to_string();
            storage.append_target_execution(&execution).await.unwrap();
        }
        let totals = |storage: BesStorage, tenant: &'static str| async move {
            storage
                .list_targets_where(|t| t == tenant)
                .await
                .unwrap()
                .into_iter()
                .map(|t| (t.tenant, t.label, t.total_executions))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            totals(storage.clone(), "acme").await,
            vec![("acme".to_string(), "//pkg:lib".to_string(), 2)]
        );
        assert_eq!(storage.list_targets().await.unwrap().len(), 2);
        assert!(totals(storage.clone(), "").await.is_empty());
        assert_eq!(
            storage.get_target_history("//pkg:lib").await.unwrap().len(),
            3
        );

        let reloaded = storage_in(temp.path()).await;
        assert_eq!(
            totals(reloaded, "globex").await,
            vec![("globex".to_string(), "//pkg:lib".to_string(), 1)]
        );
    }

    async fn storage_in(dir: &std::path::Path) -> BesStorage {
        let storage = BesStorage::new(BesConfig {
            data_dir: dir.to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        storage.warm_up().await.unwrap();
        storage
    }

    #[tokio::test]
    async fn warm_up_drops_build_directories_left_empty() {
        let temp = tempfile::TempDir::new().unwrap();
        for dir in ["stale-empty", "stale-hollow", "fresh-empty", "with-events"] {
            std::fs::create_dir(temp.path().join(dir)).unwrap();
        }
        std::fs::write(temp.path().join("with-events/events.jsonl"), "{}\n").unwrap();
        std::fs::write(temp.path().join("stale-hollow/targets.jsonl"), "").unwrap();
        let two_hours_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
        for dir in ["stale-empty", "stale-hollow", "with-events"] {
            std::fs::File::open(temp.path().join(dir))
                .unwrap()
                .set_modified(two_hours_ago)
                .unwrap();
        }

        let storage = storage_in(temp.path()).await;
        let mut listed: Vec<String> = storage
            .list_builds()
            .await
            .unwrap()
            .into_iter()
            .map(|b| b.invocation_id)
            .collect();
        listed.sort();
        assert_eq!(listed, vec!["fresh-empty", "with-events"]);
        assert!(!temp.path().join("stale-empty").exists());
        assert!(!temp.path().join("stale-hollow").exists());
    }

    fn write_event_log(dir: &std::path::Path, id: &str, lines: &[&str], age: Duration) {
        std::fs::create_dir_all(dir.join(id)).unwrap();
        let path = dir.join(id).join("events.jsonl");
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        std::fs::File::options()
            .append(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - age)
            .unwrap();
        std::fs::File::open(dir.join(id))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - age)
            .unwrap();
    }

    fn age(path: &std::path::Path, age: Duration) {
        let modified = std::time::SystemTime::now() - age;
        std::fs::File::open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    #[tokio::test]
    async fn a_build_with_a_console_but_no_event_log_is_closed_once_quiet() {
        let temp = tempfile::TempDir::new().unwrap();
        for (id, quiet) in [
            ("console-only", Duration::from_secs(2 * 3600)),
            ("console-briefly", Duration::from_secs(60)),
        ] {
            let dir = temp.path().join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("console.log"), "INFO: Invocation ID\n").unwrap();
            age(&dir.join("console.log"), quiet);
            age(&dir, quiet);
        }

        let storage = storage_in(temp.path()).await;
        storage.recover_orphans().await;

        let listed: HashMap<String, BuildStatus> = storage
            .list_builds()
            .await
            .unwrap()
            .into_iter()
            .map(|b| (b.invocation_id, b.status))
            .collect();
        assert_eq!(listed["console-only"], BuildStatus::Interrupted);
        assert_eq!(listed["console-briefly"], BuildStatus::InProgress);
        let closed = storage.get_build("console-only").await.unwrap().unwrap();
        assert!(closed.end_time.is_some());
        assert!(temp.path().join("console-only/summary.json").exists());
    }

    #[tokio::test]
    async fn builds_left_without_a_stream_are_closed_from_their_event_log() {
        let temp = tempfile::TempDir::new().unwrap();
        let started = r#"{"kind":"BuildStarted","payload":{"Started":{"command":"build","workspace_directory":"/ws","start_time":"2026-09-30T10:00:00+00:00"}}}"#;
        let ok = r#"{"kind":"ActionExecuted","payload":{"ActionExecuted":{"success":true}}}"#;
        let failed = r#"{"kind":"ActionExecuted","payload":{"ActionExecuted":{"success":false}}}"#;
        let finished = r#"{"kind":"BuildFinished","payload":{"Finished":{"overall_success":false,"exit_code":1,"finish_time":"2026-09-30T10:05:00+00:00"}}}"#;
        let two_hours = Duration::from_secs(2 * 3600);
        write_event_log(temp.path(), "cut", &[started, ok, failed], two_hours);
        write_event_log(temp.path(), "ended", &[started, ok, finished], two_hours);
        write_event_log(
            temp.path(),
            "quiet-briefly",
            &[started, ok],
            Duration::from_secs(60),
        );

        let storage = storage_in(temp.path()).await;
        storage.recover_orphans().await;

        let cut = storage.get_build("cut").await.unwrap().unwrap();
        assert_eq!(cut.status, BuildStatus::Interrupted);
        assert_eq!(cut.command, "build");
        assert_eq!(cut.start_time.as_deref(), Some("2026-09-30T10:00:00+00:00"));
        assert!(cut.end_time.is_some());
        assert_eq!((cut.total_actions, cut.failed_actions), (2, 1));
        assert!(temp.path().join("cut/summary.json").exists());

        let ended = storage.get_build("ended").await.unwrap().unwrap();
        assert_eq!(ended.status, BuildStatus::Failure);
        assert_eq!(ended.duration_ms, 5 * 60 * 1000);

        let listed: HashMap<String, BuildStatus> = storage
            .list_builds()
            .await
            .unwrap()
            .into_iter()
            .map(|b| (b.invocation_id, b.status))
            .collect();
        assert_eq!(listed["cut"], BuildStatus::Interrupted);
        assert_eq!(listed["quiet-briefly"], BuildStatus::InProgress);
        assert!(!temp.path().join("quiet-briefly/summary.json").exists());
    }

    #[tokio::test]
    async fn the_inputs_carry_the_starlark_settings_of_the_canonical_command_line() {
        use rbe_proto::build::bazel::build_event_stream::OptionsParsed;
        use rbe_proto::build::bazel::command_line::{
            command_line_section::SectionType, CommandLine, CommandLineSection,
            Option as BazelOption, OptionList,
        };
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        storage
            .store_event("ci", started("ci", "2026-10-26T18:00:00Z"))
            .await
            .unwrap();
        let options = |forms: &[&str]| CommandLineSection {
            section_label: "command options".into(),
            section_type: Some(SectionType::OptionList(OptionList {
                option: forms
                    .iter()
                    .map(|form| BazelOption {
                        combined_form: form.to_string(),
                        ..Default::default()
                    })
                    .collect(),
            })),
        };
        let command_line = |label: &str, forms: &[&str]| BuildEvent {
            payload: Some(Payload::StructuredCommandLine(CommandLine {
                command_line_label: label.into(),
                sections: vec![options(forms)],
            })),
            ..Default::default()
        };
        let events = [
            BuildEvent {
                payload: Some(Payload::OptionsParsed(OptionsParsed {
                    cmd_line: vec!["--platforms=//p:linux".into()],
                    explicit_cmd_line: vec!["--platforms=//p:linux".into()],
                    ..Default::default()
                })),
                ..Default::default()
            },
            command_line("original", &["--config=ci"]),
            command_line(
                "canonical",
                &[
                    "--platforms=//p:linux",
                    "--@@rules_python+//python/config_settings:bootstrap_impl=script",
                    "--//bazel/oci:stamp=true",
                    "--no@@rules_cuda+//cuda:enable",
                ],
            ),
            command_line("tool", &["--@@ignored//:flag=1"]),
        ];
        for event in events {
            storage.store_event("ci", event).await.unwrap();
        }

        let inputs = storage.get_build_inputs("ci").await.unwrap().unwrap();
        assert_eq!(
            inputs.starlark_options,
            [
                "--@@rules_python+//python/config_settings:bootstrap_impl=script",
                "--//bazel/oci:stamp=true",
                "--no@@rules_cuda+//cuda:enable",
            ]
        );
        assert_eq!(inputs.explicit_options, ["--platforms=//p:linux"]);
    }

    #[tokio::test]
    async fn a_running_build_serves_its_inputs() {
        use rbe_proto::build::bazel::build_event_stream::{OptionsParsed, UnstructuredCommandLine};
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        storage
            .store_event("live", started("live", "2026-10-02T10:00:00Z"))
            .await
            .unwrap();
        let args = [
            "bazel",
            "--output_base=/ob",
            "build",
            "--client_env=HOME=/home/ci",
            "--client_env=CI_JOB_TOKEN=s3cr3t",
            "--config=ci",
            "//...",
        ];
        storage
            .store_event(
                "live",
                BuildEvent {
                    payload: Some(Payload::UnstructuredCommandLine(UnstructuredCommandLine {
                        args: args.iter().map(|a| a.to_string()).collect(),
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        storage
            .store_event(
                "live",
                BuildEvent {
                    payload: Some(Payload::OptionsParsed(OptionsParsed {
                        startup_options: vec!["--output_base=/ob".into()],
                        cmd_line: vec!["--config=ci".into(), "--jobs=64".into()],
                        explicit_cmd_line: vec!["--config=ci".into()],
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let inputs = storage.get_build_inputs("live").await.unwrap().unwrap();
        assert_eq!(inputs.command_line.len(), args.len());
        assert_eq!(inputs.startup_options, vec!["--output_base=/ob"]);
        assert_eq!(inputs.options, vec!["--config=ci", "--jobs=64"]);
        assert_eq!(inputs.explicit_options, vec!["--config=ci"]);
        assert_eq!(inputs.env["HOME"], "/home/ci");
        assert_eq!(inputs.env["CI_JOB_TOKEN"], super::super::redact::REDACTED);
        assert!(storage.get_build_inputs("unknown").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_stored_build_serves_its_inputs_redacted() {
        let temp = tempfile::TempDir::new().unwrap();
        let lines = [
            r#"{"kind":"BuildStarted","payload":{"Started":{"command":"test"}}}"#,
            r#"{"kind":"UnstructuredCommandLine","payload":{"UnstructuredCommandLine":{"args":["bazel","test","--client_env=DEPLOY_TOKEN=plain","//a:b"]}}}"#,
            r#"{"kind":"OptionsParsed","payload":{"OptionsParsed":{"cmd_line":["--client_env=DEPLOY_TOKEN=plain"],"startup_options":[]}}}"#,
            r#"{"kind":"WorkspaceStatus","payload":{"WorkspaceStatus":{"item":[{"key":"BUILD_USER","value":"ci"},{"key":"BUILD_HOST","value":"runner-1"}]}}}"#,
            r#"{"kind":"Progress","payload":{"Progress":{"stdout":"","stderr":"x"}}}"#,
        ];
        std::fs::create_dir_all(temp.path().join("stored")).unwrap();
        std::fs::write(
            temp.path().join("stored/events.jsonl"),
            lines.join("\n") + "\n",
        )
        .unwrap();
        let storage = storage_in(temp.path()).await;

        let inputs = storage.get_build_inputs("stored").await.unwrap().unwrap();
        assert_eq!(inputs.env["DEPLOY_TOKEN"], super::super::redact::REDACTED);
        assert!(!inputs.command_line.iter().any(|a| a.contains("plain")));
        assert!(!inputs.options.iter().any(|a| a.contains("plain")));
        assert!(inputs.explicit_options.is_empty());
        assert_eq!(inputs.workspace_status["BUILD_USER"], "ci");
        assert_eq!(inputs.workspace_status["BUILD_HOST"], "runner-1");
    }

    #[tokio::test]
    async fn a_run_build_serves_its_original_command_line_redacted_and_repaired() {
        use rbe_proto::build::bazel::build_event_stream::{
            BuildMetadata as ProtoBuildMetadata, UnstructuredCommandLine,
        };
        use rbe_proto::build::bazel::command_line::{
            command_line_section::SectionType, ChunkList, CommandLine, CommandLineSection,
            Option as CommandLineOption, OptionList,
        };
        let chunks = |chunk: &[&str]| CommandLineSection {
            section_type: Some(SectionType::ChunkList(ChunkList {
                chunk: chunk.iter().map(|c| c.to_string()).collect(),
            })),
            ..Default::default()
        };
        let options = |forms: &[&str]| CommandLineSection {
            section_type: Some(SectionType::OptionList(OptionList {
                option: forms
                    .iter()
                    .map(|f| CommandLineOption {
                        combined_form: f.to_string(),
                        ..Default::default()
                    })
                    .collect(),
            })),
            ..Default::default()
        };
        let command_line = |label: &str, forms: &[&str]| BuildEvent {
            payload: Some(Payload::StructuredCommandLine(CommandLine {
                command_line_label: label.to_string(),
                sections: vec![
                    chunks(&["bazel"]),
                    options(&[""]),
                    chunks(&["run"]),
                    options(forms),
                    chunks(&["//:cli", "REDACTED"]),
                ],
            })),
            ..Default::default()
        };
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        let events = [
            started("run", "2026-10-05T10:00:00Z"),
            BuildEvent {
                payload: Some(Payload::UnstructuredCommandLine(UnstructuredCommandLine {
                    args: vec!["REDACTED".to_string()],
                })),
                ..Default::default()
            },
            command_line(
                "original",
                &[
                    "--client_env=CI_REPOSITORY_URL=https://gitlab-ci-token:job-secret@code.example/r.git",
                    "--build_metadata=USER=Jos\u{c3}\u{a9}",
                ],
            ),
            command_line("canonical", &["--canonical"]),
            BuildEvent {
                payload: Some(Payload::BuildMetadata(ProtoBuildMetadata {
                    metadata: HashMap::from([("USER".to_string(), "Jos\u{c3}\u{a9}".to_string())]),
                })),
                ..Default::default()
            },
        ];
        for event in events {
            storage.store_event("run", event).await.unwrap();
        }

        let inputs = storage.get_build_inputs("run").await.unwrap().unwrap();
        assert_eq!(
            inputs.command_line,
            [
                "bazel",
                "run",
                "--client_env=CI_REPOSITORY_URL=https://gitlab-ci-token:<redacted>@code.example/r.git",
                "--build_metadata=USER=José",
                "//:cli",
                "REDACTED",
            ]
        );
        assert_eq!(
            inputs.env["CI_REPOSITORY_URL"],
            "https://gitlab-ci-token:<redacted>@code.example/r.git"
        );
        let stored = storage.get_events("run", false).await.unwrap();
        let serialized = serde_json::to_string(&stored).unwrap();
        assert!(!serialized.contains("job-secret"));
        assert!(serialized.contains(r#""USER":"José""#));
    }

    #[test]
    fn target_aggregates_time_only_the_executions_that_ran_actions() {
        let mut aggregate = TargetAggregate::default();
        for duration in [0, 100, 300] {
            let mut ex = execution_for("//a:b", "i");
            ex.build_duration_ms = 60_000;
            ex.action_duration_ms = duration;
            aggregate.add(&ex);
        }
        let summary = aggregate.summary("//a:b");
        assert_eq!(summary.total_action_ms, 400);
        assert_eq!(summary.max_action_ms, 300);
        assert_eq!(summary.mean_action_ms, 200);
        assert_eq!(
            TargetAggregate::default().summary("//c:d").mean_action_ms,
            0
        );
    }

    #[test]
    fn a_replayed_cached_action_has_no_duration() {
        let at = |t: &str| parse_rfc3339(Some(t));
        let build = at("2026-09-18T21:51:46Z");
        assert_eq!(
            action_duration_ms(
                at("2026-09-12T14:50:50Z"),
                at("2026-09-18T08:02:56Z"),
                build
            ),
            0
        );
        assert_eq!(
            action_duration_ms(
                at("2026-09-18T21:51:50Z"),
                at("2026-09-18T21:51:53Z"),
                build
            ),
            3000
        );
        assert_eq!(
            action_duration_ms(
                at("2026-09-18T21:51:30Z"),
                at("2026-09-18T21:51:31Z"),
                build
            ),
            1000
        );
        assert_eq!(
            action_duration_ms(None, at("2026-09-18T21:51:53Z"), build),
            0
        );
    }

    #[test]
    fn legacy_records_with_replayed_times_are_not_timed() {
        let mut aggregate = TargetAggregate::default();
        let mut replayed = execution_for("//a:b", "old");
        replayed.build_duration_ms = 250_000;
        replayed.action_duration_ms = 493_925_786;
        aggregate.add(&replayed);
        let mut real = execution_for("//a:b", "new");
        real.build_duration_ms = 250_000;
        real.action_duration_ms = 4_000;
        aggregate.add(&real);
        let summary = aggregate.summary("//a:b");
        assert_eq!(
            (
                summary.total_action_ms,
                summary.max_action_ms,
                summary.mean_action_ms
            ),
            (4_000, 4_000, 4_000)
        );
    }

    #[test]
    fn test_aggregates_count_runs_without_a_status() {
        let mut aggregate = TestAggregate::default();
        for status in ["PASSED", "NO_STATUS", "", "FAILED"] {
            aggregate.add(&TestExecution {
                label: "//a:t".to_string(),
                invocation_id: "i".to_string(),
                status: status.to_string(),
                cached_locally: false,
                cached_remotely: false,
                start_time: None,
                end_time: None,
                duration_ms: 0,
                tenant: String::new(),
            });
        }
        let summary = aggregate.summary("//a:t");
        assert_eq!(
            (
                summary.passed_count,
                summary.failed_count,
                summary.no_status_count
            ),
            (1, 1, 2)
        );
    }

    #[tokio::test]
    async fn test_results_keep_their_status_start_and_duration() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        storage
            .store_event("tests", started("tests", "2026-10-02T10:00:00Z"))
            .await
            .unwrap();
        for (label, status) in [
            ("//a:ok_test", TestStatus::Passed),
            ("//a:bad_test", TestStatus::Failed),
        ] {
            storage
                .store_event(
                    "tests",
                    BuildEvent {
                        id: Some(BuildEventId {
                            id: Some(build_event_id::Id::TestResult(
                                rbe_proto::build::bazel::build_event_stream::build_event_id::TestResultId {
                                    label: label.to_string(),
                                    ..Default::default()
                                },
                            )),
                        }),
                        payload: Some(Payload::TestResult(TestResult {
                            status: status as i32,
                            test_attempt_start: Some(prost_types::Timestamp {
                                seconds: DateTime::parse_from_rfc3339("2026-10-02T10:00:05Z")
                                    .unwrap()
                                    .timestamp(),
                                nanos: 0,
                            }),
                            test_attempt_duration: Some(prost_types::Duration {
                                seconds: 2,
                                nanos: 500_000_000,
                            }),
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        storage
            .store_event("tests", finished(false, "2026-10-02T10:01:00Z"))
            .await
            .unwrap();
        storage.store_event("tests", last_message()).await.unwrap();

        let ok = storage.get_test_history("//a:ok_test").await.unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].status, "PASSED");
        assert_eq!(ok[0].duration_ms, 2500);
        assert_eq!(
            parse_rfc3339(ok[0].start_time.as_deref()),
            parse_rfc3339(Some("2026-10-02T10:00:05Z"))
        );
        assert_eq!(
            parse_rfc3339(ok[0].end_time.as_deref()),
            parse_rfc3339(Some("2026-10-02T10:00:07.500Z"))
        );
        let bad = storage.get_test_history("//a:bad_test").await.unwrap();
        assert_eq!(bad[0].status, "FAILED");

        let tests = storage.list_tests().await.unwrap();
        let passed: usize = tests.iter().map(|t| t.passed_count).sum();
        let failed: usize = tests.iter().map(|t| t.failed_count).sum();
        assert_eq!((passed, failed), (1, 1));
    }

    #[test]
    fn stored_test_statuses_read_as_names() {
        assert_eq!(test_status_name(Some(&serde_json::json!(1))), "PASSED");
        assert_eq!(test_status_name(Some(&serde_json::json!(4))), "FAILED");
        assert_eq!(test_status_name(Some(&serde_json::json!(99))), "NO_STATUS");
        assert_eq!(test_status_name(Some(&serde_json::json!("FLAKY"))), "FLAKY");
        assert_eq!(test_status_name(None), "NO_STATUS");
    }

    #[tokio::test]
    async fn warm_up_keeps_builds_that_streamed_in_before_it() {
        let temp = tempfile::TempDir::new().unwrap();
        let earlier = storage_in(temp.path()).await;
        record_build(
            &earlier,
            "on-disk",
            "2030-01-01T10:00:00Z",
            "2030-01-01T10:01:00Z",
            true,
        )
        .await;
        drop(earlier);

        let storage = BesStorage::new(BesConfig {
            data_dir: temp.path().to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        storage
            .store_event("live", started("live", "2030-01-02T10:00:00Z"))
            .await
            .unwrap();
        assert_eq!(
            storage.list_builds().await.unwrap().len(),
            1,
            "before warm_up the listing holds only the live build"
        );

        storage.warm_up().await.unwrap();
        let builds = storage.list_builds().await.unwrap();
        let ids: Vec<&str> = builds.iter().map(|b| b.invocation_id.as_str()).collect();
        assert_eq!(ids, vec!["live", "on-disk"]);
        assert_eq!(
            storage.get_build("live").await.unwrap().unwrap().status,
            BuildStatus::InProgress
        );
    }

    #[tokio::test]
    async fn a_build_belongs_to_the_tenant_that_claimed_it() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        let acme = Tenant::parse("acme").unwrap();
        let globex = Tenant::parse("globex").unwrap();

        storage.claim_tenant("b1", &acme).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(temp.path().join("b1/tenant")).unwrap(),
            "acme"
        );
        storage
            .store_event("b1", started("b1", "2026-10-15T10:00:00Z"))
            .await
            .unwrap();
        assert_eq!(
            storage.get_build("b1").await.unwrap().unwrap().tenant,
            "acme"
        );
        assert!(storage.claim_tenant("b1", &acme).await.is_ok());
        assert_eq!(
            storage.claim_tenant("b1", &globex).await.unwrap_err(),
            "acme",
            "another tenant may not add events to the build"
        );
        assert_eq!(
            storage
                .claim_tenant("b1", &Tenant::shared())
                .await
                .unwrap_err(),
            "acme"
        );

        storage.claim_tenant("b2", &Tenant::shared()).await.unwrap();
        assert!(!temp.path().join("b2/tenant").exists());
    }

    #[test]
    fn a_summary_rebuilt_from_the_events_keeps_its_tenant() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = temp.path().join("b1");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("events.jsonl"), "{}\n").unwrap();
        assert_eq!(
            summary_from_event_log(&dir.join("events.jsonl"), "b1")
                .unwrap()
                .tenant,
            ""
        );
        std::fs::write(dir.join("tenant"), "acme").unwrap();
        assert_eq!(
            summary_from_event_log(&dir.join("events.jsonl"), "b1")
                .unwrap()
                .tenant,
            "acme"
        );
    }

    fn started(invocation_id: &str, start: &str) -> BuildEvent {
        BuildEvent {
            id: Some(BuildEventId {
                id: Some(build_event_id::Id::Started(
                    rbe_proto::build::bazel::build_event_stream::build_event_id::BuildStartedId {},
                )),
            }),
            payload: Some(Payload::Started(BuildStarted {
                uuid: invocation_id.to_string(),
                command: "build".to_string(),
                start_time: Some(prost_types::Timestamp {
                    seconds: DateTime::parse_from_rfc3339(start).unwrap().timestamp(),
                    nanos: 0,
                }),
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    fn finished(success: bool, end: &str) -> BuildEvent {
        BuildEvent {
            payload: Some(Payload::Finished(BuildFinished {
                overall_success: success,
                finish_time: Some(prost_types::Timestamp {
                    seconds: DateTime::parse_from_rfc3339(end).unwrap().timestamp(),
                    nanos: 0,
                }),
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    fn last_message() -> BuildEvent {
        BuildEvent {
            last_message: true,
            ..Default::default()
        }
    }

    async fn record_build(storage: &BesStorage, id: &str, start: &str, end: &str, ok: bool) {
        storage.store_event(id, started(id, start)).await.unwrap();
        storage.store_event(id, finished(ok, end)).await.unwrap();
        storage.store_event(id, last_message()).await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_target_appends_stay_line_delimited() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(storage_in(temp.path()).await);
        let tasks = (0..60).map(|i| {
            let storage = storage.clone();
            tokio::spawn(async move {
                storage
                    .append_target_execution(&execution_for(
                        &format!("//t:{i}"),
                        &format!("inv-{i}"),
                    ))
                    .await
                    .unwrap();
            })
        });
        for task in tasks {
            task.await.unwrap();
        }
        let content = std::fs::read_to_string(temp.path().join("targets.jsonl")).unwrap();
        let mut count = 0;
        for line in content.lines() {
            serde_json::from_str::<TargetExecution>(line)
                .unwrap_or_else(|e| panic!("line {count} does not parse: {e}: {line}"));
            count += 1;
        }
        assert_eq!(count, 60);
    }

    #[tokio::test]
    async fn a_history_page_holds_the_newest_records_and_counts_them_all() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut lines = String::new();
        for i in 0..1500 {
            lines.push_str(
                &serde_json::to_string(&execution_for("//a:lib", &format!("inv-{i}"))).unwrap(),
            );
            lines.push('\n');
        }
        lines.push_str(&serde_json::to_string(&execution_for("//b:other", "inv-x")).unwrap());
        lines.push('\n');
        std::fs::write(temp.path().join("targets.jsonl"), lines).unwrap();
        let storage = storage_in(temp.path()).await;
        storage.wait_label_index().await;
        let ids = |page: &Page<TargetExecution>| -> Vec<String> {
            page.items.iter().map(|e| e.invocation_id.clone()).collect()
        };

        let first = storage
            .get_target_history_page("//a:lib", 200, 0, |_| true, true)
            .await
            .unwrap();
        assert_eq!(first.total, 1500);
        assert_eq!(first.items.len(), 200);
        assert_eq!(ids(&first)[0], "inv-1499");
        assert_eq!(ids(&first)[199], "inv-1300");

        let last = storage
            .get_target_history_page("//a:lib", 200, 1400, |_| true, true)
            .await
            .unwrap();
        assert_eq!((last.total, last.items.len()), (1500, 100));
        assert_eq!(ids(&last).last().unwrap(), "inv-0");

        let second = storage
            .get_target_history_page("//a:lib", 200, 200, |_| true, true)
            .await
            .unwrap();
        assert_eq!(second.items.len(), 200);
        assert_eq!(ids(&second)[0], "inv-1299");
        assert_eq!(ids(&second)[199], "inv-1100");

        let beyond = storage
            .get_target_history_page("//a:lib", 1000, usize::MAX, |_| true, true)
            .await
            .unwrap();
        assert_eq!((beyond.total, beyond.items.len()), (1500, 0));

        let hidden = storage
            .get_target_history_page("//a:lib", 200, 0, |_| true, false)
            .await
            .unwrap();
        assert_eq!(
            (hidden.total, hidden.items.len()),
            (0, 0),
            "builds of no known tenant are the platform's"
        );
    }

    fn test_run(label: &str, invocation_id: &str) -> TestExecution {
        TestExecution {
            label: label.to_string(),
            invocation_id: invocation_id.to_string(),
            status: "PASSED".to_string(),
            cached_locally: false,
            cached_remotely: false,
            start_time: None,
            end_time: None,
            duration_ms: 1,
            tenant: String::new(),
        }
    }

    #[tokio::test]
    async fn a_test_history_page_holds_the_newest_runs_and_counts_them_all() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut runs: Vec<TestExecution> = (0..5)
            .map(|i| test_run("//a:test", &format!("inv-{i}")))
            .collect();
        runs.insert(2, test_run("//b:other", "inv-x"));
        let mut lines = String::new();
        for run in &runs {
            lines.push_str(&serde_json::to_string(run).unwrap());
            lines.push('\n');
        }
        std::fs::write(temp.path().join("tests.jsonl"), lines).unwrap();
        let loading = BesStorage::new(BesConfig {
            data_dir: temp.path().to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let check = |storage: BesStorage, source: &'static str| async move {
            let page = |label: &'static str, limit, offset| {
                let storage = storage.clone();
                async move {
                    let page = storage
                        .get_test_history_page(label, limit, offset, |_| true, true)
                        .await
                        .unwrap();
                    let ids: Vec<String> =
                        page.items.into_iter().map(|e| e.invocation_id).collect();
                    (page.total, ids)
                }
            };
            let ids = |ids: &[&str]| ids.iter().map(|i| i.to_string()).collect::<Vec<_>>();
            assert_eq!(
                page("//a:test", 2, 0).await,
                (5, ids(&["inv-4", "inv-3"])),
                "{source}"
            );
            assert_eq!(
                page("//a:test", 10, 3).await,
                (5, ids(&["inv-1", "inv-0"])),
                "{source}"
            );
            assert_eq!(page("//a:test", 2, 9).await, (5, ids(&[])), "{source}");
            assert_eq!(page("//no:test", 2, 0).await, (0, ids(&[])), "{source}");
        };

        loading.wait_label_index().await;
        loading.label_index_ready.store(false, Ordering::Release);
        assert!(!loading.history_loaded());
        check(loading, "the global history").await;
        let loaded = storage_in(temp.path()).await;
        loaded.wait_label_index().await;
        check(loaded, "the label file").await;
    }

    #[tokio::test]
    async fn a_test_history_page_shows_only_the_tenants_the_caller_sees() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        for (id, tenant) in [("acme-1", "acme"), ("globex-1", "globex")] {
            storage
                .claim_tenant(id, &Tenant::parse(tenant).unwrap())
                .await
                .unwrap();
            storage
                .store_event(id, started(id, "2026-10-15T10:00:00Z"))
                .await
                .unwrap();
        }
        for id in ["acme-1", "globex-1", "unknown"] {
            storage
                .append_test_execution(&test_run("//a:test", id))
                .await
                .unwrap();
        }

        let acme = storage
            .get_test_history_page("//a:test", 10, 0, |tenant| tenant == "acme", false)
            .await
            .unwrap();
        assert_eq!((acme.total, acme.items.len()), (1, 1));
        assert_eq!(acme.items[0].invocation_id, "acme-1");
        let platform = storage
            .get_test_history_page("//a:test", 10, 0, |_| false, true)
            .await
            .unwrap();
        assert_eq!((platform.total, platform.items.len()), (1, 1));
        assert_eq!(
            platform.items[0].invocation_id, "unknown",
            "builds of no known tenant are the platform's"
        );
    }

    #[tokio::test]
    async fn the_misses_of_a_build_come_by_target_and_mnemonic_most_first() {
        let temp = tempfile::TempDir::new().unwrap();
        let log = Arc::new(ActionCacheLog::new());
        let storage = storage_in(temp.path())
            .await
            .with_action_cache_log(log.clone());
        for (target, mnemonic, hit, times) in [
            ("//b:lib", "Rustc", false, 2),
            ("//b:lib", "Clippy", false, 5),
            ("//b:lib", "Rustc", true, 3),
            ("//a:lib", "Rustc", false, 2),
            ("//c:hit", "Rustc", true, 1),
        ] {
            for _ in 0..times {
                log.record("inv", target, mnemonic, hit).await;
            }
        }
        record_build(
            &storage,
            "inv",
            "2026-09-01T10:00:00Z",
            "2026-09-01T10:01:00Z",
            true,
        )
        .await;

        let misses: Vec<(String, String, u64, u64)> = storage
            .get_misses("inv")
            .await
            .unwrap()
            .into_iter()
            .map(|m| (m.label, m.mnemonic, m.misses, m.hits))
            .collect();
        let row = |label: &str, mnemonic: &str, misses, hits| {
            (label.to_string(), mnemonic.to_string(), misses, hits)
        };
        assert_eq!(
            misses,
            vec![
                row("//b:lib", "Clippy", 5, 3),
                row("//a:lib", "Rustc", 2, 0),
                row("//b:lib", "Rustc", 2, 3),
            ]
        );
        assert!(storage.get_misses("unknown").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn load_salvages_records_concatenated_on_one_line() {
        let temp = tempfile::TempDir::new().unwrap();
        let first = serde_json::to_string(&execution_for("//a:first", "inv-1")).unwrap();
        let second = serde_json::to_string(&execution_for("//b:second", "inv-2")).unwrap();
        let third = serde_json::to_string(&execution_for("//c:third", "inv-3")).unwrap();
        std::fs::write(
            temp.path().join("targets.jsonl"),
            format!("{first}{second}\n{third}\n"),
        )
        .unwrap();

        let storage = storage_in(temp.path()).await;
        let mut labels: Vec<String> = storage
            .list_targets()
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.label)
            .collect();
        labels.sort();
        assert_eq!(labels, vec!["//a:first", "//b:second", "//c:third"]);

        storage.wait_label_index().await;
        for (label, invocation_id) in [("//a:first", "inv-1"), ("//b:second", "inv-2")] {
            let history = storage.get_target_history(label).await.unwrap();
            assert_eq!(
                history.len(),
                1,
                "{label} must reach its per-label history even when its record shared a line"
            );
            assert_eq!(history[0].invocation_id, invocation_id);
        }
    }

    #[tokio::test]
    async fn finished_builds_leave_memory_and_stay_listed() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        record_build(
            &storage,
            "inv-a",
            "2026-09-01T10:00:00Z",
            "2026-09-01T10:01:00Z",
            true,
        )
        .await;

        assert!(storage.invocations.is_empty());
        let listed = storage.list_builds().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].status, BuildStatus::Success);
        assert!(temp.path().join("inv-a/summary.json").exists());
        assert!(temp.path().join("inv-a/targets.jsonl").exists());

        let events = storage.get_events("inv-a", false).await.unwrap();
        assert_eq!(events.len(), 3);
        let build = storage.get_build("inv-a").await.unwrap().unwrap();
        assert_eq!(build.status, BuildStatus::Success);
        assert!(storage.get_build("missing").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn listing_pages_newest_first_with_cursor() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        for i in 1..=5 {
            let start = format!("2026-09-0{i}T10:00:00Z");
            let end = format!("2026-09-0{i}T10:05:00Z");
            record_build(&storage, &format!("inv-{i}"), &start, &end, i % 2 == 0).await;
        }
        let first = storage.list_builds_page(2, None, |_| true).await.unwrap();
        assert_eq!(first.total, 5);
        let ids: Vec<&str> = first
            .builds
            .iter()
            .map(|b| b.invocation_id.as_str())
            .collect();
        assert_eq!(ids, vec!["inv-5", "inv-4"]);
        let cursor = first.next_cursor.expect("more pages");

        let second = storage
            .list_builds_page(2, Some(&cursor), |_| true)
            .await
            .unwrap();
        let ids: Vec<&str> = second
            .builds
            .iter()
            .map(|b| b.invocation_id.as_str())
            .collect();
        assert_eq!(ids, vec!["inv-3", "inv-2"]);
        let cursor = second.next_cursor.expect("last page pending");

        let third = storage
            .list_builds_page(2, Some(&cursor), |_| true)
            .await
            .unwrap();
        let ids: Vec<&str> = third
            .builds
            .iter()
            .map(|b| b.invocation_id.as_str())
            .collect();
        assert_eq!(ids, vec!["inv-1"]);
        assert!(third.next_cursor.is_none());

        let failed = storage
            .list_builds_page(10, None, |b| b.status == BuildStatus::Failure)
            .await
            .unwrap();
        assert_eq!(failed.total, 3);

        let stats = storage.stats().await.unwrap();
        assert_eq!(stats.total_builds, 5);
        assert_eq!(stats.successful_builds, 2);
        assert_eq!(stats.failed_builds, 3);
    }

    #[tokio::test]
    async fn storing_events_records_the_lock_wait_and_the_event_time() {
        let temp = tempfile::TempDir::new().unwrap();
        let metrics = Arc::new(Metrics::new());
        let storage = storage_in(temp.path()).await.with_metrics(metrics.clone());
        record_build(
            &storage,
            "inv-m",
            "2026-09-01T10:00:00Z",
            "2026-09-01T10:01:00Z",
            true,
        )
        .await;

        let output = metrics.gather();
        for phase in ["lock_wait", "event"] {
            let count = output
                .lines()
                .find(|l| {
                    l.starts_with(&format!("rbe_bes_store_seconds_count{{phase=\"{phase}\"}}"))
                })
                .unwrap_or_else(|| panic!("no {phase} series"));
            assert_ne!(count.rsplit(' ').next(), Some("0"), "{count}");
        }
    }

    #[tokio::test]
    async fn a_probe_that_fails_is_not_a_failed_build() {
        use rbe_proto::build::bazel::build_event_stream;

        let temp = tempfile::TempDir::new().unwrap();
        let metrics = Arc::new(Metrics::new());
        let storage = storage_in(temp.path()).await.with_metrics(metrics.clone());
        for (id, probe, ok) in [
            ("build", false, false),
            ("probe", true, false),
            ("passing-probe", true, true),
        ] {
            storage
                .store_event(id, started(id, "2026-09-01T10:00:00Z"))
                .await
                .unwrap();
            let metadata = probe.then(|| ("FERRIS_PROBE".to_string(), "digests".to_string()));
            storage
                .store_event(
                    id,
                    BuildEvent {
                        payload: Some(Payload::BuildMetadata(build_event_stream::BuildMetadata {
                            metadata: metadata.into_iter().collect(),
                        })),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let action = build_event_stream::ActionExecuted::default();
            storage
                .store_event(
                    id,
                    BuildEvent {
                        payload: Some(Payload::Action(action)),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            storage
                .store_event(id, finished(ok, "2026-09-01T10:01:00Z"))
                .await
                .unwrap();
        }

        let stats = storage.stats().await.unwrap();
        assert_eq!(
            (
                stats.total_builds,
                stats.successful_builds,
                stats.failed_builds,
                stats.probe_builds
            ),
            (3, 1, 1, 1)
        );
        assert_eq!(stats.failed_actions, 2, "the failed probe's is left out");
        let output = metrics.gather();
        for status in ["success", "failure", "probe"] {
            let series = format!("status=\"{status}\"}} 1");
            assert!(
                output
                    .lines()
                    .any(|l| l.starts_with("rbe_bes_builds_total{") && l.ends_with(&series)),
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn the_stats_tell_executed_actions_from_cached_and_internal_ones() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        assert_eq!(storage.stats().await.unwrap().since, None);
        for (id, start) in [
            ("newer", "2026-09-02T10:00:00Z"),
            ("older", "2026-09-01T10:00:00Z"),
        ] {
            storage.store_event(id, started(id, start)).await.unwrap();
            storage
                .store_event(
                    id,
                    BuildEvent {
                        payload: Some(Payload::BuildMetrics(BuildMetrics {
                            action_summary: Some(ActionSummary {
                                runner_count: vec![
                                    runner("total", 65),
                                    runner("remote cache hit", 53),
                                    runner("disk cache hit", 1),
                                    runner("internal", 3),
                                    runner("remote", 6),
                                    runner("linux-sandbox", 2),
                                ],
                                ..Default::default()
                            }),
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            storage
                .store_event(id, finished(true, "2026-09-03T10:00:00Z"))
                .await
                .unwrap();
        }

        let stats = storage.stats().await.unwrap();
        assert_eq!(
            (
                stats.total_actions,
                stats.executed_actions,
                stats.cached_actions
            ),
            (130, 16, 108)
        );
        assert_eq!(stats.since.as_deref(), Some("2026-09-01T10:00:00+00:00"));
    }

    #[tokio::test]
    async fn only_the_leader_counts_the_builds_every_replica_finishes() {
        let counted = |metrics: &Metrics| {
            metrics
                .gather()
                .lines()
                .filter(|l| {
                    l.starts_with("rbe_bes_builds_total{")
                        || l.starts_with("rbe_bes_build_duration_seconds_count{")
                })
                .map(|l| l.rsplit(' ').next().unwrap().parse::<u64>().unwrap())
                .collect::<Vec<_>>()
        };
        let temp = tempfile::TempDir::new().unwrap();
        let metrics = Arc::new(Metrics::new());
        let (control, role) = Role::new(false);
        let storage = storage_in(temp.path())
            .await
            .with_metrics(metrics.clone())
            .with_role(role);
        let record = |id: &'static str| {
            record_build(
                &storage,
                id,
                "2026-09-01T10:00:00Z",
                "2026-09-01T10:01:00Z",
                true,
            )
        };

        record("followed").await;
        assert_eq!(counted(&metrics), Vec::<u64>::new());
        control.set_leader(true);
        record("led").await;
        assert_eq!(counted(&metrics), vec![1, 1]);
        control.set_leader(false);
        record("followed-again").await;
        assert_eq!(counted(&metrics), vec![1, 1]);
        assert_eq!(storage.list_builds().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn index_survives_a_restart() {
        let temp = tempfile::TempDir::new().unwrap();
        {
            let storage = storage_in(temp.path()).await;
            record_build(
                &storage,
                "inv-a",
                "2026-09-01T10:00:00Z",
                "2026-09-01T10:01:00Z",
                true,
            )
            .await;
        }
        let storage = storage_in(temp.path()).await;
        let listed = storage.list_builds().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].invocation_id, "inv-a");
    }

    #[tokio::test]
    async fn retention_drops_old_builds_and_compacts_histories() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut storage = storage_in(temp.path()).await;
        record_build(
            &storage,
            "old",
            "2020-01-01T10:00:00Z",
            "2020-01-01T10:01:00Z",
            true,
        )
        .await;
        record_build(
            &storage,
            "new",
            "2099-01-01T10:00:00Z",
            "2099-01-01T10:01:00Z",
            true,
        )
        .await;
        storage
            .append_target_execution(&execution_for("//a:lib", "old"))
            .await
            .unwrap();
        storage
            .append_target_execution(&execution_for("//a:lib", "new"))
            .await
            .unwrap();

        storage.config.max_retention_days = Some(30);
        let removed = storage.apply_retention().await.unwrap();
        assert_eq!(removed, 1);
        assert!(!temp.path().join("old").exists());
        assert!(temp.path().join("new").exists());
        assert_eq!(storage.list_builds().await.unwrap().len(), 1);

        let history = storage.get_target_history("//a:lib").await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].invocation_id, "new");
        let targets = storage.list_targets().await.unwrap();
        assert_eq!(targets[0].total_executions, 1);
    }

    #[tokio::test]
    async fn build_targets_come_from_the_invocation_file() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        record_build(
            &storage,
            "inv-a",
            "2026-09-01T10:00:00Z",
            "2026-09-01T10:01:00Z",
            true,
        )
        .await;
        std::fs::create_dir_all(temp.path().join("legacy")).unwrap();
        storage
            .append_target_execution(&execution_for("//x:legacy", "legacy"))
            .await
            .unwrap();

        assert!(storage.get_build_targets("inv-a").await.unwrap().is_empty());
        let legacy = storage.get_build_targets("legacy").await.unwrap();
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].label, "//x:legacy");
        assert!(temp.path().join("legacy/targets.jsonl").exists());
        std::fs::remove_file(temp.path().join("targets.jsonl")).unwrap();
        let again = storage.get_build_targets("legacy").await.unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].label, "//x:legacy");
        assert!(storage
            .get_build_targets("unknown")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn a_running_build_does_not_read_the_global_history() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        storage
            .store_event("running", started("running", "2026-09-01T10:00:00Z"))
            .await
            .unwrap();
        storage
            .append_target_execution(&execution_for("//x:stale", "running"))
            .await
            .unwrap();

        assert!(storage
            .get_build_targets("running")
            .await
            .unwrap()
            .is_empty());
        assert!(!temp.path().join("running/targets.jsonl").exists());
    }

    #[tokio::test]
    async fn reading_the_targets_of_a_build_without_events_writes_nothing() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        std::fs::create_dir(temp.path().join("hollow")).unwrap();

        assert!(storage
            .get_build_targets("hollow")
            .await
            .unwrap()
            .is_empty());
        assert!(!temp.path().join("hollow/targets.jsonl").exists());
    }

    fn age_stream_end(storage: &BesStorage, invocation_id: &str) {
        let mut state = storage.invocations.get_mut(invocation_id).unwrap();
        state.stream_ended_at = Some(Instant::now() - STREAM_RESUME_GRACE);
    }

    #[tokio::test]
    async fn a_cut_stream_not_resumed_in_time_closes_the_build() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        storage
            .store_event("cut", started("cut", "2030-01-02T10:00:00Z"))
            .await
            .unwrap();
        storage.stream_ended("cut");
        storage.close_abandoned(None).await;
        assert_eq!(
            storage.stats().await.unwrap().in_progress_builds,
            1,
            "Bazel still has its retries"
        );

        age_stream_end(&storage, "cut");
        storage.close_abandoned(None).await;
        let build = storage.get_build("cut").await.unwrap().unwrap();
        assert_eq!(build.status, BuildStatus::Interrupted);
        assert!(build.end_time.is_some());
        assert!(temp.path().join("cut/summary.json").exists());
        let stats = storage.stats().await.unwrap();
        assert_eq!(stats.in_progress_builds, 0);
        assert_eq!(stats.interrupted_builds, 1);
    }

    fn age_last_event(storage: &BesStorage, invocation_id: &str) {
        let mut state = storage.invocations.get_mut(invocation_id).unwrap();
        state.last_event_at = Instant::now() - STREAM_RESUME_GRACE;
    }

    #[tokio::test]
    async fn the_leader_closes_a_build_it_only_replayed_once_it_falls_silent() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        storage
            .store_event("replayed", started("replayed", "2030-01-02T10:00:00Z"))
            .await
            .unwrap();
        age_last_event(&storage, "replayed");

        storage.close_abandoned(None).await;
        storage.close_abandoned(Some(Instant::now())).await;
        assert_eq!(
            storage.get_build("replayed").await.unwrap().unwrap().status,
            BuildStatus::InProgress,
            "a follower waits for the leader, and a new leader gives Bazel its retries"
        );

        storage
            .close_abandoned(Some(Instant::now() - STREAM_RESUME_GRACE))
            .await;
        let build = storage.get_build("replayed").await.unwrap().unwrap();
        assert_eq!(build.status, BuildStatus::Interrupted);
        assert!(temp.path().join("replayed/summary.json").exists());
    }

    #[tokio::test]
    async fn the_leader_keeps_a_quiet_build_its_own_stream_feeds() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        storage.stream_resumed("quiet");
        storage
            .store_event("quiet", started("quiet", "2030-01-02T10:00:00Z"))
            .await
            .unwrap();
        age_last_event(&storage, "quiet");

        storage
            .close_abandoned(Some(Instant::now() - STREAM_RESUME_GRACE))
            .await;
        assert_eq!(
            storage.get_build("quiet").await.unwrap().unwrap().status,
            BuildStatus::InProgress
        );

        storage.stream_detached("quiet");
        storage
            .close_abandoned(Some(Instant::now() - STREAM_RESUME_GRACE))
            .await;
        assert_eq!(
            storage.get_build("quiet").await.unwrap().unwrap().status,
            BuildStatus::Interrupted,
            "once its stream is gone without a stream end, nothing else would close it"
        );
    }

    #[tokio::test]
    async fn an_abandoned_build_closes_when_bazel_sent_its_last_event() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        storage
            .store_event("late", started("late", "2030-01-02T10:00:00Z"))
            .await
            .unwrap();
        let sent = DateTime::parse_from_rfc3339("2030-01-02T10:01:30Z")
            .unwrap()
            .with_timezone(&Utc);
        storage.record_event_time("late", sent);
        storage.record_event_time(
            "late",
            DateTime::parse_from_rfc3339("2030-01-02T10:00:10Z")
                .unwrap()
                .with_timezone(&Utc),
        );
        storage.stream_ended("late");
        age_stream_end(&storage, "late");

        storage.close_abandoned(None).await;
        let build = storage.get_build("late").await.unwrap().unwrap();
        assert_eq!(build.status, BuildStatus::Interrupted);
        assert_eq!(
            build
                .end_time
                .as_deref()
                .map(|t| DateTime::parse_from_rfc3339(t).unwrap()),
            Some(sent.into()),
            "a replay applies old events now: the end is when Bazel sent the latest one"
        );
        assert_eq!(build.duration_ms, 90_000);
    }

    #[tokio::test]
    async fn a_resumed_stream_keeps_the_build_running() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        storage
            .store_event("resumed", started("resumed", "2030-01-02T10:00:00Z"))
            .await
            .unwrap();
        storage.stream_ended("resumed");
        age_stream_end(&storage, "resumed");
        storage.stream_resumed("resumed");
        storage.close_abandoned(None).await;
        assert_eq!(
            storage.get_build("resumed").await.unwrap().unwrap().status,
            BuildStatus::InProgress
        );
    }

    #[tokio::test]
    async fn a_build_left_without_summary_lists_what_its_events_say() {
        let temp = tempfile::TempDir::new().unwrap();
        let writer = storage_in(temp.path()).await;
        writer
            .store_event("partial", started("partial", "2030-01-02T10:00:00Z"))
            .await
            .unwrap();
        drop(writer);
        assert!(!temp.path().join("partial/summary.json").exists());

        let storage = storage_in(temp.path()).await;
        let builds = storage.list_builds().await.unwrap();
        assert_eq!(builds.len(), 1);
        assert_eq!(builds[0].status, BuildStatus::InProgress);
        assert_eq!(builds[0].command, "build");
        assert!(builds[0].start_time.is_some());
    }

    #[tokio::test]
    async fn a_stream_that_ends_without_build_finished_is_interrupted() {
        use rbe_proto::build::bazel::build_event_stream::Aborted;
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        #[allow(deprecated)]
        let started = BuildEvent {
            payload: Some(Payload::Started(BuildStarted {
                uuid: "aborted".to_string(),
                command: "build".to_string(),
                start_time_millis: 1_790_000_000_000,
                ..Default::default()
            })),
            ..Default::default()
        };
        storage.store_event("aborted", started).await.unwrap();
        storage
            .store_event(
                "aborted",
                BuildEvent {
                    payload: Some(Payload::Aborted(Aborted::default())),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        storage
            .store_event("aborted", last_message())
            .await
            .unwrap();

        let build = storage.get_build("aborted").await.unwrap().unwrap();
        assert_eq!(build.status, BuildStatus::Interrupted);
        assert!(build.start_time.is_some());
        assert!(build.end_time.is_some());
        let stats = storage.stats().await.unwrap();
        assert_eq!((stats.in_progress_builds, stats.interrupted_builds), (0, 1));
    }

    #[tokio::test]
    async fn label_histories_serve_target_detail_after_migration() {
        let temp = tempfile::TempDir::new().unwrap();
        let first = serde_json::to_string(&execution_for("//a:lib", "inv-1")).unwrap();
        let second = serde_json::to_string(&execution_for("//b:lib", "inv-2")).unwrap();
        std::fs::write(
            temp.path().join("targets.jsonl"),
            format!("{first}\n{second}\n"),
        )
        .unwrap();

        let storage = storage_in(temp.path()).await;
        storage.wait_label_index().await;
        assert!(temp.path().join("by-label/.complete").exists());
        assert!(storage.config.target_label_path("//a:lib").exists());

        storage
            .append_target_execution(&execution_for("//a:lib", "inv-3"))
            .await
            .unwrap();
        let history = storage.get_target_history("//a:lib").await.unwrap();
        let ids: Vec<&str> = history.iter().map(|e| e.invocation_id.as_str()).collect();
        assert_eq!(ids, vec!["inv-1", "inv-3"]);
        assert_eq!(
            storage.get_target_history("//b:lib").await.unwrap().len(),
            1
        );
        assert!(storage
            .get_target_history("//c:none")
            .await
            .unwrap()
            .is_empty());

        let again = storage_in(temp.path()).await;
        again.wait_label_index().await;
        assert_eq!(
            again.get_target_history("//a:lib").await.unwrap().len(),
            2,
            "a restart finds the sentinel and does not migrate again"
        );
    }

    /// Records builds that ended `hours_ago`, each padded with one MB of
    /// events, and returns their end times.
    async fn record_padded_builds(
        storage: &BesStorage,
        dir: &std::path::Path,
        builds: &[(&str, i64)],
    ) -> Vec<DateTime<Utc>> {
        let mut ends = Vec::new();
        for (id, hours_ago) in builds {
            let end = Utc::now() - chrono::Duration::hours(*hours_ago);
            let end = DateTime::from_timestamp(end.timestamp(), 0).unwrap();
            let start = end - chrono::Duration::minutes(1);
            record_build(storage, id, &start.to_rfc3339(), &end.to_rfc3339(), true).await;
            std::fs::write(dir.join(id).join("padding"), vec![1u8; 1 << 20]).unwrap();
            ends.push(end);
        }
        ends
    }

    #[tokio::test]
    async fn the_size_cap_evicts_the_oldest_builds_and_persists_the_floor() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut storage = storage_in(temp.path()).await;
        let ends = record_padded_builds(
            &storage,
            temp.path(),
            &[("b1", 30), ("b2", 20), ("b3", 10), ("b4", 0)],
        )
        .await;
        let (total, _) = storage.measure_disk().await.unwrap();
        storage.config.max_size_bytes = Some(total - 1_200_000);

        assert_eq!(storage.apply_retention().await.unwrap(), 2);
        for (id, kept) in [("b1", false), ("b2", false), ("b3", true), ("b4", true)] {
            assert_eq!(temp.path().join(id).exists(), kept, "{id}");
        }
        let cutoff = storage.retention_cutoff().unwrap();
        assert!(ends[1] < cutoff && cutoff < ends[2]);
        assert_eq!(storage.list_builds().await.unwrap().len(), 2);
        assert_eq!(storage.apply_retention().await.unwrap(), 0, "under the cap");

        let reopened = storage_in(temp.path()).await;
        assert_eq!(reopened.retention_cutoff(), Some(cutoff));
        record_build(
            &reopened,
            "late-b2",
            &(ends[1] - chrono::Duration::minutes(1)).to_rfc3339(),
            &ends[1].to_rfc3339(),
            true,
        )
        .await;
        assert!(reopened.is_past_retention("late-b2").await);
        assert!(!reopened.is_past_retention("b3").await);
    }

    #[tokio::test]
    async fn the_size_cap_never_evicts_builds_within_one_retention_interval() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut storage = storage_in(temp.path()).await;
        record_padded_builds(&storage, temp.path(), &[("old", 30), ("recent", 1)]).await;
        storage.config.max_size_bytes = Some(1);

        assert_eq!(storage.apply_retention().await.unwrap(), 1);
        assert!(!temp.path().join("old").exists());
        assert!(temp.path().join("recent").exists());
    }

    #[tokio::test]
    async fn the_floor_only_rises() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        let later = Utc::now();
        storage.raise_retention_floor(later).await.unwrap();
        storage
            .raise_retention_floor(later - chrono::Duration::days(1))
            .await
            .unwrap();
        assert_eq!(storage.retention_cutoff(), Some(later));
        assert_eq!(
            std::fs::read_to_string(temp.path().join(".retention-floor")).unwrap(),
            later.to_rfc3339()
        );
    }

    #[tokio::test]
    async fn retention_compacts_label_histories() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut storage = storage_in(temp.path()).await;
        storage.wait_label_index().await;
        record_build(
            &storage,
            "old",
            "2020-01-01T10:00:00Z",
            "2020-01-01T10:01:00Z",
            true,
        )
        .await;
        record_build(
            &storage,
            "new",
            "2099-01-01T10:00:00Z",
            "2099-01-01T10:01:00Z",
            true,
        )
        .await;
        storage
            .append_target_execution(&execution_for("//a:lib", "old"))
            .await
            .unwrap();
        storage
            .append_target_execution(&execution_for("//a:lib", "new"))
            .await
            .unwrap();
        storage
            .append_target_execution(&execution_for("//gone:lib", "old"))
            .await
            .unwrap();

        storage.config.max_retention_days = Some(30);
        assert_eq!(storage.apply_retention().await.unwrap(), 1);
        let history = storage.get_target_history("//a:lib").await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].invocation_id, "new");
        assert!(!storage.config.target_label_path("//gone:lib").exists());
    }

    #[tokio::test]
    async fn targets_page_filters_and_counts() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        for (label, id) in [("//a:lib", "i1"), ("//a:lib", "i2"), ("//b:bin", "i3")] {
            storage
                .append_target_execution(&execution_for(label, id))
                .await
                .unwrap();
        }
        let mut failed = execution_for("//c:test", "i4");
        failed.status = TargetExecutionStatus::Failure;
        storage.append_target_execution(&failed).await.unwrap();

        let page = storage
            .list_targets_page(10, 0, "", None, |_| true)
            .await
            .unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.items[0].label, "//a:lib");

        let page = storage
            .list_targets_page(1, 1, "", None, |_| true)
            .await
            .unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.items.len(), 1);

        let page = storage
            .list_targets_page(10, 0, "B:", None, |_| true)
            .await
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].label, "//b:bin");

        let page = storage
            .list_targets_page(10, 0, "", Some(TargetExecutionStatus::Failure), |_| true)
            .await
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].label, "//c:test");
    }

    #[tokio::test]
    async fn important_events_are_filtered_while_streaming() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        std::fs::create_dir_all(temp.path().join("inv-x")).unwrap();
        let lines = [
            r#"{"kind":"Progress","payload":{"Progress":{"stdout":"","stderr":"x"}}}"#,
            r#"{"kind":"ActionExecuted","payload":{"ActionExecuted":{"success":true}}}"#,
            r#"{"kind":"ActionExecuted","payload":{"ActionExecuted":{"success":false}}}"#,
            r#"{"kind":"TargetComplete","payload":{"Completed":{"success":true}}}"#,
            r#"{"kind":"TestResult","payload":{"TestResult":{"status":1}}}"#,
            r#"{"kind":"TestResult","payload":{"TestResult":{"status":4}}}"#,
            r#"{"kind":"BuildFinished","payload":{"Finished":{"overall_success":false}}}"#,
        ];
        std::fs::write(
            temp.path().join("inv-x/events.jsonl"),
            lines.join("\n") + "\n",
        )
        .unwrap();

        let important = storage.get_events("inv-x", true).await.unwrap();
        let kinds: Vec<&str> = important
            .iter()
            .map(|e| e["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, vec!["ActionExecuted", "TestResult", "BuildFinished"]);
        assert_eq!(storage.get_events("inv-x", false).await.unwrap().len(), 7);
    }

    fn action_executed(
        mnemonic: &str,
        label: &str,
        start: &str,
        end: &str,
        success: bool,
    ) -> BuildEvent {
        BuildEvent {
            payload: Some(Payload::Action(ActionExecuted {
                success,
                r#type: mnemonic.to_string(),
                label: label.to_string(),
                start_time: Some(prost_types::Timestamp {
                    seconds: DateTime::parse_from_rfc3339(start).unwrap().timestamp(),
                    nanos: 0,
                }),
                end_time: Some(prost_types::Timestamp {
                    seconds: DateTime::parse_from_rfc3339(end).unwrap().timestamp(),
                    nanos: 0,
                }),
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn action_timeline_ranks_mnemonics_by_total_duration_and_names_the_longest() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = storage_in(temp.path()).await;
        storage
            .store_event(
                "inv-1",
                action_executed(
                    "CppCompile",
                    "//a:one",
                    "2030-01-01T10:00:00Z",
                    "2030-01-01T10:00:05Z",
                    true,
                ),
            )
            .await
            .unwrap();
        storage
            .store_event(
                "inv-1",
                action_executed(
                    "CppCompile",
                    "//a:two",
                    "2030-01-01T10:00:05Z",
                    "2030-01-01T10:00:40Z",
                    false,
                ),
            )
            .await
            .unwrap();
        storage
            .store_event(
                "inv-1",
                action_executed(
                    "Genrule",
                    "//b:gen",
                    "2030-01-01T10:00:00Z",
                    "2030-01-01T10:00:02Z",
                    true,
                ),
            )
            .await
            .unwrap();

        let timeline = storage.get_action_timeline("inv-1").await.unwrap();
        assert_eq!(timeline.len(), 2);

        assert_eq!(timeline[0].mnemonic, "CppCompile");
        assert_eq!(timeline[0].action_count, 2);
        assert_eq!(timeline[0].failed_count, 1);
        assert_eq!(timeline[0].total_duration_ms, 5_000 + 35_000);
        assert_eq!(timeline[0].longest_label.as_deref(), Some("//a:two"));
        assert_eq!(timeline[0].longest_duration_ms, 35_000);
        assert_eq!(
            timeline[0].min_start.as_deref(),
            Some("2030-01-01T10:00:00+00:00")
        );
        assert_eq!(
            timeline[0].max_end.as_deref(),
            Some("2030-01-01T10:00:40+00:00")
        );

        assert_eq!(timeline[1].mnemonic, "Genrule");
        assert_eq!(timeline[1].action_count, 1);
        assert_eq!(timeline[1].failed_count, 0);
        assert_eq!(timeline[1].total_duration_ms, 2_000);
    }
}
