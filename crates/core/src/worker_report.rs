//! What workers report: the outcome of an execution and the fleet's load.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::types::DigestInfo;

/// Outcome of one execution. Stdout and stderr travel either inline or as
/// CAS digests, never both.
#[derive(Debug, Clone)]
pub struct ExecutionResult {
    pub execution_id: String,
    /// Process exit code; `-1` when the process could not be started or was
    /// terminated by a signal.
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Where the worker stored stdout or stderr in the CAS when it did not
    /// fit inline; the bytes are then empty.
    pub stdout_digest: Option<DigestInfo>,
    pub stderr_digest: Option<DigestInfo>,
    pub output_files: Vec<OutputFile>,
    pub output_directories: Vec<OutputDirectory>,
    pub output_symlinks: Vec<OutputSymlink>,
    pub execution_duration: Duration,
    /// Why the action could not run at all; `exit_code` is meaningless then.
    pub error: Option<String>,
    /// Inputs missing from the CAS when the worker materialized the input
    /// root: the client must upload them again.
    pub missing_blobs: Vec<DigestInfo>,
    /// The worker killed the action when its timeout expired.
    pub timed_out: bool,
    /// The worker that ran the action; empty when unknown.
    pub worker_id: String,
    pub timestamps: PhaseTimestamps,
    /// What the worker materialized as the action's inputs.
    pub input_stats: Option<InputStats>,
}

/// Input files and bytes of one execution, with its heaviest groups.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputStats {
    pub files: u64,
    pub bytes: u64,
    pub groups: Vec<InputGroup>,
    /// Files reused from the execroot or the worker's blob cache.
    pub cached_files: u64,
    /// Bytes fetched from the CAS.
    pub downloaded_bytes: u64,
    /// Seconds since the worker's blob cache was created; `0` from a worker
    /// that predates the field.
    pub cache_age_secs: u64,
}

/// Files and bytes of the inputs under one group of paths.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct InputGroup {
    pub name: String,
    pub files: u64,
    pub bytes: u64,
}

/// When each phase of an execution happened on the worker, in Unix
/// milliseconds; `0` for a phase that did not happen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PhaseTimestamps {
    pub worker_start_ms: i64,
    pub input_fetch_start_ms: i64,
    pub input_fetch_completed_ms: i64,
    pub execution_start_ms: i64,
    pub execution_completed_ms: i64,
    pub output_upload_start_ms: i64,
    pub output_upload_completed_ms: i64,
    pub worker_completed_ms: i64,
}

/// A produced file, already uploaded to the CAS.
#[derive(Debug, Clone)]
pub struct OutputFile {
    pub path: String,
    pub digest: String,
    pub size_bytes: i64,
    pub is_executable: bool,
}

/// A produced directory, uploaded to the CAS as a `Tree`.
#[derive(Debug, Clone)]
pub struct OutputDirectory {
    pub path: String,
    pub digest: String,
    pub size_bytes: i64,
}

/// A produced output that is a symlink, reported as such rather than followed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputSymlink {
    pub path: String,
    /// The link's content exactly as `readlink` returns it.
    pub target: String,
}

/// Capacity and load of the worker fleet at one instant.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FleetLoad {
    /// Workers not marked unhealthy.
    pub workers: usize,
    /// Execution slots across those workers.
    pub slots: usize,
    /// Slots of those workers with nothing assigned.
    pub free_slots: usize,
    /// Executions assigned to any worker and not yet reported.
    pub running: usize,
}
