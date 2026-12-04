//! `ferris-runner produce`: a central producer of warm generations
//! (docs/ephemeral-runners.md). It keeps warm the profile FerrisRBE leases
//! it (`POST /api/warm-leases`) on a dm-thin volume mounted where the jobs
//! keep their cache, and on every new commit of the default branch
//! checkpoints the server, freezes the volume and pushes the snapshot as a
//! block image for job pods on any node.
//!
//! Its state is one JSON file, written whole after each step that took
//! effect, so a producer killed at any point starts again from the last
//! complete one. A volume a killed producer left a snapshot device on is
//! cleaned up before the first round. SIGTERM stops it between steps.

use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use rbe_core::warm_protocol::WarmProfile;
use rbe_core::warm_protocol::{LeaseAnswer, LeaseRequest, Published, RoundReport};
use serde::{Deserialize, Serialize};

use crate::prepare::endpoint_host;
use crate::{bazel_server, image, volume};

/// The user the jobs run as: the producer checks out, builds and owns the
/// generation's files as it, so a job finds them as its own. The defaults
/// are the runner image's `podman`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct JobUser {
    pub(crate) name: String,
    pub(crate) home: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
}

impl JobUser {
    /// `FERRIS_JOB_USER`, `FERRIS_JOB_HOME`, `FERRIS_JOB_UID` and
    /// `FERRIS_JOB_GID` as `var` reads them, each with its default.
    fn from_lookup(var: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let id = |name: &str| -> Result<u32> {
            var(name).map_or(Ok(1000), |text| {
                text.parse()
                    .with_context(|| format!("{name} takes a numeric id, not {text:?}"))
            })
        };
        let name = var("FERRIS_JOB_USER").unwrap_or_else(|| "podman".into());
        Ok(Self {
            home: var("FERRIS_JOB_HOME").unwrap_or_else(|| format!("/home/{name}")),
            uid: id("FERRIS_JOB_UID")?,
            gid: id("FERRIS_JOB_GID")?,
            name,
        })
    }
}

static JOB_USER: OnceLock<JobUser> = OnceLock::new();

/// The job user of this process, read from the environment on first use;
/// `Settings::from_env` reads it first, so a bad id stops the producer at
/// start rather than here.
pub(crate) fn job_user() -> &'static JobUser {
    JOB_USER.get_or_init(|| {
        JobUser::from_lookup(rbe_core::env::non_empty).expect("FERRIS_JOB_* checked at start")
    })
}

pub(crate) const CLONE_DEPTH: &str = "--depth=50";
/// How long a profile change waits for the old servers' processes to let
/// go of the volume.
const UNMOUNT_WAIT: Duration = Duration::from_secs(30);
/// The command after a cold one still re-evaluates rules_java's local
/// toolchain repos: replaying twice keeps the jobs from doing it. The second
/// replay also brings the file watcher back after a first one that had to
/// stat every file (`--nowatchfs`), so the dump carries it.
pub(crate) const REPLAYS: usize = 2;
/// The download mode a replay of a profile takes when the server sends none,
/// as one that predates `download_outputs` does: what every replay used until
/// then. Bazel's own default, `toplevel`, filled the build profile's image with
/// every output of `//...` (56 GiB), on every node and in S3.
const DEFAULT_DOWNLOADS: &str = "minimal";
/// Credentials come from the environment, never from the checkout's
/// `.git/config`, which every job pod inherits.
const CREDENTIAL_HELPER: &str = "credential.helper=!f() { echo \"username=${FERRIS_GIT_USER:-}\"; echo \"password=${FERRIS_GIT_TOKEN:-}\"; }; f";

/// What a replay takes from the producer's environment. The Bazel server
/// the first replay starts keeps its client's environment, and the dump of
/// that server reaches every job, so the producer's tokens stay out of it.
const REPLAY_ENV: &[&str] = &["LANG", "LC_ALL", "LC_CTYPE", "PATH", "TMPDIR", "TZ"];
/// What a replay sets itself on top of [`REPLAY_ENV`].
const SET_BY_REPLAY: &[&str] = &["GITLAB_CI", "HOME", "LOGNAME", "USER", TOKEN_FILE_VAR];
/// What a shell exports on its own, so a `tools/bazel` wrapper in bash puts
/// it in the server's environment whatever the replay passed.
const SET_BY_SHELL: &[&str] = &["OLDPWD", "PWD", "SHLVL", "_"];
/// Names the file `ferris-runner get` reads the FerrisRBE token from, so the
/// token is in no replay's environment.
pub(crate) const TOKEN_FILE_VAR: &str = "FERRIS_CI_TOKEN_FILE";

/// Where a runner image keeps the jobs' credential helper, which the
/// replays use too when no other is named.
const MOUNTED_CREDENTIAL_HELPER: &str = "/etc/rbe/rbe_credential_helper";

/// The credential helper the replays hand to Bazel for FerrisRBE's hosts:
/// `FERRIS_CREDENTIAL_HELPER`, which must exist; else, with a token to give,
/// this binary (`ferris-runner get`), which reads it from the file
/// [`TOKEN_FILE_VAR`] names; else the mounted one; else none, which the
/// replays of an authenticated server then fail without, so it is said.
fn credential_helper(
    named: Option<String>,
    mounted: &Path,
    token: bool,
    own: impl FnOnce() -> std::io::Result<PathBuf>,
) -> Result<Option<PathBuf>> {
    if let Some(named) = named {
        let helper = PathBuf::from(named);
        anyhow::ensure!(
            helper.exists(),
            "FERRIS_CREDENTIAL_HELPER names {}, which does not exist",
            helper.display()
        );
        return Ok(Some(helper));
    }
    if token {
        return Ok(Some(
            own().context("locating this binary for `ferris-runner get`")?,
        ));
    }
    if mounted.exists() {
        return Ok(Some(mounted.to_path_buf()));
    }
    eprintln!(
        "ferris: no credential helper ({} absent, no FERRIS_CI_TOKEN): replays reach FerrisRBE without credentials",
        mounted.display()
    );
    Ok(None)
}

/// The URL the producer clones `repo` from: the profile's repository as CI
/// names it, plus `FERRIS_CLONE_SUFFIX` for a forge that wants one (`.git`).
fn clone_url(repo: &str) -> String {
    with_suffix(repo, rbe_core::env::non_empty("FERRIS_CLONE_SUFFIX"))
}

fn with_suffix(repo: &str, suffix: Option<String>) -> String {
    format!("{repo}{}", suffix.unwrap_or_default())
}

struct Settings {
    pod: String,
    ordinal: String,
    dir: PathBuf,
    cache: PathBuf,
    scratch: PathBuf,
    metrics: PathBuf,
    interval: Duration,
    idle_gc: Duration,
    pool_size: u64,
    api: String,
    token: String,
    origins: Vec<String>,
    bes_backend: Option<String>,
    credential_helper: Option<PathBuf>,
    /// What the replays pass on from this environment: [`REPLAY_ENV`] and
    /// the names `FERRIS_REPLAY_ENV` lists.
    replay_env: Vec<String>,
    /// The profile the pod was launched for (`produce --once`).
    want: Option<String>,
}

impl Settings {
    fn from_env() -> Result<Self> {
        let var = rbe_core::env::non_empty;
        let required = |name: &str| var(name).with_context(|| format!("{name} is required"));
        let seconds = |name: &str, default: u64| -> Result<Duration> {
            Ok(Duration::from_secs(match var(name) {
                Some(text) => text
                    .parse()
                    .with_context(|| format!("{name} takes seconds"))?,
                None => default,
            }))
        };
        let pod = required("POD_NAME")?;
        let ordinal = pod.rsplit('-').next().unwrap_or_default().to_string();
        let dir = PathBuf::from(var("FERRIS_DIR").unwrap_or_else(|| "/var/lib/ferris".into()))
            .join(format!("producer-{ordinal}"));
        let job = JobUser::from_lookup(var)?;
        let job = JOB_USER.get_or_init(|| job);
        Ok(Self {
            scratch: var("FERRIS_SCRATCH").map_or_else(|| dir.join("scratch"), PathBuf::from),
            cache: PathBuf::from(
                var("FERRIS_CACHE").unwrap_or_else(|| format!("{}/.cache", job.home)),
            ),
            metrics: PathBuf::from(
                var("FERRIS_METRICS_DIR").unwrap_or_else(|| "/var/lib/ferris-metrics".into()),
            ),
            interval: seconds("FERRIS_INTERVAL", 300)?,
            idle_gc: seconds("FERRIS_IDLE_GC_SECONDS", 30)?,
            pool_size: volume::parse_size(
                &var("FERRIS_POOL_SIZE").unwrap_or_else(|| "200G".into()),
            )?,
            api: required("FERRIS_API_URL")?
                .trim_end_matches('/')
                .to_string(),
            token: var("FERRIS_CI_TOKEN").unwrap_or_default(),
            origins: required("FERRIS_ORIGINS")?
                .split_whitespace()
                .map(String::from)
                .collect(),
            bes_backend: var("FERRIS_BES_BACKEND"),
            want: var("FERRIS_PROFILE"),
            credential_helper: credential_helper(
                var("FERRIS_CREDENTIAL_HELPER"),
                Path::new(MOUNTED_CREDENTIAL_HELPER),
                var("FERRIS_CI_TOKEN").is_some(),
                std::env::current_exe,
            )?,
            replay_env: replay_env_names(var("FERRIS_REPLAY_ENV")),
            pod,
            ordinal,
            dir,
        })
    }

    fn pool(&self) -> String {
        format!("ferris-pool-{}", self.ordinal)
    }

    fn work(&self) -> String {
        format!("ferris-work-{}", self.ordinal)
    }

    fn snap(&self) -> String {
        format!("ferris-snap-{}", self.ordinal)
    }
}

/// What a producer remembers across restarts.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct State {
    /// The profile its volume holds.
    profile: Option<String>,
    /// The commit its newest image was warmed at.
    last_head: Option<String>,
    /// Its newest image, announced with every lease renewal.
    published: Option<Published>,
}

impl State {
    fn path(dir: &Path) -> PathBuf {
        dir.join("state.json")
    }

    /// The state file, or the files the bash producer kept, so a node it
    /// ran on keeps its warm volume.
    fn load(dir: &Path) -> Result<Self> {
        match std::fs::read(Self::path(dir)) {
            Ok(data) => return Ok(serde_json::from_slice(&data)?),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            Err(_) => {}
        }
        let text = |name: &str| {
            std::fs::read_to_string(dir.join(name))
                .ok()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
        };
        Ok(Self {
            profile: text("profile-id"),
            last_head: text("last-head"),
            published: text("published.json").and_then(|json| serde_json::from_str(&json).ok()),
        })
    }

    fn save(&self, dir: &Path) -> Result<()> {
        let path = Self::path(dir);
        let partial = path.with_extension("partial");
        std::fs::write(&partial, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&partial, &path)?;
        Ok(())
    }
}

/// Gauges for node-exporter's textfile collector, replaced whole.
pub(crate) struct Gauges {
    pub(crate) file: PathBuf,
    pub(crate) values: BTreeMap<String, f64>,
}

impl Gauges {
    pub(crate) fn set(&mut self, name: &str, labels: &str, value: f64) {
        self.values.insert(format!("{name}{{{labels}}}"), value);
    }

    pub(crate) fn publish(&self) -> Result<()> {
        std::fs::create_dir_all(self.file.parent().context("gauges without a directory")?)?;
        let text: String = self
            .values
            .iter()
            .map(|(name, value)| format!("{name} {value}\n"))
            .collect();
        let partial = self.file.with_extension("tmp");
        std::fs::write(&partial, text)?;
        std::fs::set_permissions(
            &partial,
            std::os::unix::fs::PermissionsExt::from_mode(0o644),
        )?;
        std::fs::rename(&partial, &self.file)?;
        Ok(())
    }
}

pub(crate) fn log(message: impl std::fmt::Display) {
    println!("{} {message}", chrono::Utc::now().format("%FT%TZ"));
}

/// Reaps the orphans a producer adopts as the container's PID 1, such as a
/// daemonized Bazel server that exited. Called between commands only, so it
/// never takes the status of a child a `Command` still waits for.
pub(crate) fn reap_orphans() {
    let mut status = 0;
    while unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) } > 0 {}
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn request_stop(_signal: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// Makes SIGTERM and SIGINT ask the producer to stop at its next step. As
/// the container's PID 1 it would otherwise ignore SIGTERM and wait out the
/// pod's grace period for SIGKILL. Commands it runs get the default
/// handlers back when they exec.
pub(crate) fn stop_on_signals() -> Result<()> {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let installed = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = request_stop as extern "C" fn(libc::c_int) as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut())
        };
        if installed != 0 {
            return Err(std::io::Error::last_os_error()).context("installing the stop handler");
        }
    }
    Ok(())
}

pub(crate) fn stopping() -> bool {
    STOP.load(Ordering::Relaxed)
}

/// Sleeps for `duration`, or until asked to stop: false then.
pub(crate) fn pause(duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    while !stopping() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(Duration::from_millis(200)));
    }
    false
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// A command run as the job user, with its home and the environment
/// `runuser` would give it.
pub(crate) fn as_job_user(program: &str) -> Command {
    let job = job_user();
    let mut command = Command::new(program);
    command
        .uid(job.uid)
        .gid(job.gid)
        .env("HOME", &job.home)
        .env("USER", &job.name)
        .env("LOGNAME", &job.name);
    command
}

/// A file removed when it goes out of scope, so the token file lasts no
/// longer than the replays, even when one fails.
struct RemovedOnDrop(Option<PathBuf>);

impl Drop for RemovedOnDrop {
    fn drop(&mut self) {
        if let Some(file) = &self.0 {
            let _ = std::fs::remove_file(file);
        }
    }
}

/// [`REPLAY_ENV`] and the names in `extra`, separated by commas or spaces.
fn replay_env_names(extra: Option<String>) -> Vec<String> {
    let mut names: Vec<String> = REPLAY_ENV.iter().map(|name| name.to_string()).collect();
    for name in extra.iter().flat_map(|extra| extra.split([',', ' '])) {
        if !name.is_empty() && !names.iter().any(|known| known == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// `bazel` as the job user with nothing of the producer's environment but
/// `passed`, and the token file, if any.
fn replay_bazel(passed: &[String], token_file: Option<&Path>) -> Command {
    let job = job_user();
    let mut command = Command::new("bazel");
    command.uid(job.uid).gid(job.gid).env_clear();
    for name in passed {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .env("HOME", &job.home)
        .env("USER", &job.name)
        .env("LOGNAME", &job.name)
        .env("GITLAB_CI", "true");
    if let Some(file) = token_file {
        command.env(TOKEN_FILE_VAR, file);
    }
    command
}

/// The names in `server` that came from the producer's environment
/// (`producer`) without a replay passing them on: a server resumed from an
/// image made before the replays had an environment of their own carries
/// the producer's tokens.
fn inherited(server: &[String], producer: &[String], passed: &[String]) -> Vec<String> {
    let mut names: Vec<String> = server
        .iter()
        .filter(|name| producer.contains(name))
        .filter(|name| !passed.contains(name))
        .filter(|name| !SET_BY_REPLAY.contains(&name.as_str()))
        .filter(|name| !SET_BY_SHELL.contains(&name.as_str()))
        .cloned()
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The names of this process's environment.
fn producer_env_names() -> Vec<String> {
    std::env::vars_os()
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .collect()
}

pub(crate) fn git(args: &[&str]) -> Command {
    let mut command = as_job_user("git");
    command.args(["-c", CREDENTIAL_HELPER]).args(args);
    command
}

pub(crate) fn run(mut command: Command, what: &str) -> Result<String> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {what}"))?;
    if !output.status.success() {
        bail!(
            "{what} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The profile's output base and the output user root above it.
fn output_dirs(profile: &WarmProfile) -> Result<(String, PathBuf)> {
    let output_base =
        startup_value(profile, "output_base").context("the profile has no --output_base")?;
    let root = startup_value(profile, "output_user_root").map_or_else(
        || {
            Path::new(&output_base)
                .parent()
                .map(Path::to_path_buf)
                .context("the output base has no parent")
        },
        |root| Ok(PathBuf::from(root)),
    )?;
    Ok((output_base, root))
}

/// The `--remote_download_outputs` mode the jobs of `profile` build with, so
/// its image holds what they run and no more.
fn download_outputs(profile: &WarmProfile) -> &str {
    if profile.download_outputs.is_empty() {
        DEFAULT_DOWNLOADS
    } else {
        &profile.download_outputs
    }
}

/// The image a stateless round starts from: the one the leader serves for
/// the profile, by its generation name, or `warm/<profile>/latest` when it
/// serves none (a profile never warmed, or a leader without S3 to restore
/// from). The alias lives in the Action Cache, written by whichever replica
/// took the push and read from whichever answers the round: a replica whose
/// disk kept an older copy sent every round of 2026-11-06 cold, re-uploading
/// nearly every chunk.
fn base_image_name(served: Option<&Published>, profile: &str) -> String {
    served.map_or_else(|| image::latest_name(profile), |image| image.image.clone())
}

/// The generation name (`warm/<profile>/<generation>`) of the image pushed
/// with `metadata`: what a round read through the `latest` alias is really
/// called, so the image it pushes can name it as the one it replaces.
fn generation_name(metadata: &BTreeMap<String, String>) -> Option<String> {
    let (profile, generation) = (metadata.get("profile")?, metadata.get("generation")?);
    Some(format!("warm/{profile}/{generation}"))
}

/// The commit the profile's repository has at `HEAD`.
fn remote_head(profile: &WarmProfile) -> Result<String> {
    let line = run(
        git(&["ls-remote", &clone_url(&profile.repo_url), "HEAD"]),
        "git ls-remote",
    )?;
    line.split_whitespace()
        .next()
        .map(String::from)
        .with_context(|| format!("{} has no HEAD", profile.repo_url))
}

/// The value of startup option `--<name>=` in `profile`, the last one wins.
fn startup_value(profile: &WarmProfile, name: &str) -> Option<String> {
    let prefix = format!("--{name}=");
    profile
        .startup_options
        .iter()
        .rev()
        .find_map(|option| option.strip_prefix(&prefix).map(String::from))
}

/// Whether a replay's Build Event Protocol file shows its analysis done: a
/// top-level target configured, which a warm server reports on every
/// command, not only the cold one.
fn analyzed(bep: &str) -> bool {
    bep.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .any(|event| {
            event["id"].get("targetConfigured").is_some() && event.get("configured").is_some()
        })
}

/// `bazel --ignore_all_rc_files <startup options> <command> <reporting>
/// <options> <replayed> -- <patterns>`. The profile's startup options and
/// options are what the job's server ran with, rc files included, so reading
/// the rc files again would repeat them: a server started with `--host_jvm_args` twice is
/// one the job's client kills ("startup options are different"), and repeated
/// list options such as `--extra_toolchains` configure another build. The
/// Aspect CLI the jobs run Bazel through expands the rc files itself and passes
/// `--ignore_all_rc_files` too.
fn replay_command_line(
    profile: &WarmProfile,
    reporting: &[String],
    stat_everything: bool,
) -> Vec<String> {
    let patterns = profile
        .args
        .iter()
        .position(|arg| arg == "--")
        .map_or(&[][..], |at| &profile.args[at + 1..]);
    std::iter::once("--ignore_all_rc_files".to_string())
        .chain(profile.startup_options.iter().cloned())
        .chain([profile.command.clone()])
        .chain(reporting.iter().cloned())
        .chain(profile.options.iter().cloned())
        .chain(profile.replayed.iter().cloned())
        .chain(stat_everything.then(|| "--nowatchfs".to_string()))
        .chain(["--".to_string()])
        .chain(patterns.iter().cloned())
        .collect()
}

/// The `path` of every `local_path_override` in `module`, the text of the
/// root `MODULE.bazel`.
fn local_module_paths(module: &str) -> Vec<String> {
    module
        .split("local_path_override(")
        .skip(1)
        .filter_map(|call| {
            let call = &call[..call.find(')').unwrap_or(call.len())];
            let value = call.split("path").skip(1).find_map(|rest| {
                let rest = rest.trim_start().strip_prefix('=')?.trim_start();
                let rest = rest.strip_prefix('"')?;
                Some(rest[..rest.find('"')?].trim_end_matches('/').to_string())
            });
            value
        })
        .collect()
}

/// The paths among `paths` that Bazel reads but its inotify watcher never
/// covers: those of a local module (`local_path_override` in `module`, the
/// root `MODULE.bazel`) inside a directory `.bazelignore` (its text in
/// `ignore`) lists. Bazel never reads the other ignored directories, so
/// changes there need no sweep.
fn missed_by_watcher<'a>(
    ignore: &str,
    module: &str,
    paths: impl Iterator<Item = &'a str>,
) -> Vec<String> {
    let under = |path: &str, dir: &str| path == dir || path.starts_with(&format!("{dir}/"));
    let ignored: Vec<&str> = ignore
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.trim_end_matches('/'))
        .collect();
    let modules = local_module_paths(module);
    paths
        .filter(|path| {
            ignored.iter().any(|dir| under(path, dir))
                && modules.iter().any(|module| under(path, module))
        })
        .map(str::to_string)
        .collect()
}

/// `--credential_helper=<host>=<helper>` for every gRPC host the replay talks
/// to. The jobs get these from `/etc/bazel.bazelrc`, which the replay ignores
/// with the other rc files; without them the BES and the remote cache turn the
/// replay away. Scoped to those hosts so the token never goes to a download.
fn credential_helpers(
    helper: &Path,
    profile: &WarmProfile,
    bes_backend: Option<&str>,
) -> Vec<String> {
    let endpoints = profile.options.iter().filter_map(|option| {
        ["--remote_cache=", "--remote_executor=", "--bes_backend="]
            .iter()
            .find_map(|flag| option.strip_prefix(flag))
    });
    let mut hosts: Vec<String> = endpoints
        .chain(bes_backend)
        .filter_map(endpoint_host)
        .collect();
    hosts.sort();
    hosts.dedup();
    hosts
        .into_iter()
        .map(|host| format!("--credential_helper={host}={}", helper.display()))
        .collect()
}

struct Producer {
    settings: Settings,
    state: State,
    gauges: Gauges,
    runtime: Option<tokio::runtime::Runtime>,
    /// What the last replay took, reported with the image it leads to.
    warm_secs: f64,
}

pub fn run_central() -> Result<()> {
    stop_on_signals()?;
    let settings = Settings::from_env()?;
    std::fs::create_dir_all(&settings.dir)?;
    std::fs::create_dir_all(&settings.scratch)?;
    let state = State::load(&settings.dir)?;
    let gauges = Gauges {
        file: settings
            .metrics
            .join(format!("ferris_producer_{}.prom", settings.ordinal)),
        values: BTreeMap::new(),
    };
    let mut producer = Producer {
        settings,
        state,
        gauges,
        runtime: None,
        warm_secs: 0.0,
    };
    producer.setup_volume()?;
    run(
        git(&[
            "config",
            "--global",
            "url.https://github.com/.insteadOf",
            "git@github.com:",
        ]),
        "git config",
    )?;
    bazel_server::reserve_pids()?;
    loop {
        if let Err(e) = producer.round() {
            log(format!("{e:#}"));
        }
        reap_orphans();
        if !pause(producer.settings.interval) {
            log("stopping, as asked");
            return Ok(());
        }
    }
}

/// `ferris-runner produce --once`: one round of a producer that keeps nothing
/// between rounds, so it can run in a pod that goes away after it. It leases
/// a profile and, unless `warm/<profile>/latest` was warmed at the
/// repository's HEAD already (then it only announces that image), starts
/// from that image mounted read-write over a loop device: it brings the
/// servers back, replays the profile at the new commit, dumps them and
/// pushes the file. Without an image, or when a server does not come back,
/// it warms over what the volume holds.
pub fn run_once() -> Result<()> {
    stop_on_signals()?;
    let settings = Settings::from_env()?;
    std::fs::create_dir_all(&settings.dir)?;
    std::fs::create_dir_all(&settings.scratch)?;
    let gauges = Gauges {
        file: settings
            .metrics
            .join(format!("ferris_producer_{}.prom", settings.ordinal)),
        values: BTreeMap::new(),
    };
    let mut producer = Producer {
        settings,
        state: State::default(),
        gauges,
        runtime: None,
        warm_secs: 0.0,
    };
    run(
        git(&[
            "config",
            "--global",
            "url.https://github.com/.insteadOf",
            "git@github.com:",
        ]),
        "git config",
    )?;
    let outcome = producer.once();
    if let Err(e) = producer.gauges.publish() {
        log(format!("could not write the gauges: {e:#}"));
    }
    reap_orphans();
    outcome
}

impl Producer {
    /// A runtime for the HTTP and CAS calls, created on first use. Dropped
    /// before anything that forks a restored process, though a checkpoint
    /// does not need that.
    fn runtime(&mut self) -> Result<&tokio::runtime::Runtime> {
        if self.runtime.is_none() {
            self.runtime = Some(tokio::runtime::Runtime::new()?);
        }
        Ok(self.runtime.as_ref().expect("just created"))
    }

    /// The pool, its volume mounted at the cache directory, and no snapshot
    /// device left from a producer killed mid-publish.
    fn setup_volume(&self) -> Result<volume::Pool> {
        let s = &self.settings;
        let pool = volume::Pool::open(&s.dir, &s.pool(), Some(s.pool_size))?;
        if !volume::deactivate(&s.snap())? {
            bail!("{} is still open from an earlier publish", s.snap());
        }
        pool.discard_pending()?;
        let device = pool.volume(&s.work())?;
        volume::mount_volume(&device, &s.cache, Some((job_user().uid, job_user().gid)))?;
        if let Err(e) = volume::trim(&s.cache) {
            log(format!("could not trim {}: {e:#}", s.cache.display()));
        }
        Ok(pool)
    }

    /// A new profile starts from an empty volume: another workspace's output
    /// bases would only take space, and a deleted thin volume frees its
    /// blocks inside data.img but never shrinks the file.
    fn reset_volume(&mut self) -> Result<()> {
        let s = &self.settings;
        bazel_server::stop_servers(&s.cache.join("bazel"));
        volume::unmount_when_free(&s.cache, UNMOUNT_WAIT)?;
        volume::Pool::destroy(&s.dir, &s.pool(), &[&s.snap(), &s.work()])?;
        self.state = State::default();
        self.state.save(&self.settings.dir)?;
        self.setup_volume()?;
        Ok(())
    }

    fn lease(&mut self) -> Result<Option<WarmProfile>> {
        Ok(self.lease_with_image()?.map(|(profile, _)| profile))
    }

    /// Leases a profile and takes the image the leader serves for it.
    fn lease_with_image(&mut self) -> Result<Option<(WarmProfile, Option<Published>)>> {
        let request = LeaseRequest {
            producer: self.settings.pod.clone(),
            current: self.state.profile.clone(),
            repos: self.settings.origins.clone(),
            cache_dir: self.settings.cache.display().to_string(),
            published: self.state.published.clone(),
            want: self.settings.want.clone(),
        };
        let url = format!("{}/api/warm-leases", self.settings.api);
        let token = self.settings.token.clone();
        let body = serde_json::to_vec(&request)?;
        let answer: LeaseAnswer = self.runtime()?.block_on(async move {
            let client = rbe_tls_roots::http_client_builder()
                .timeout(Duration::from_secs(120))
                .build()?;
            let response = client
                .post(url)
                .bearer_auth(token)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await?
                .error_for_status()?;
            let data = response.bytes().await?;
            anyhow::Ok(serde_json::from_slice::<LeaseAnswer>(&data)?)
        })?;
        Ok(answer.profile.map(|profile| (profile, answer.image)))
    }

    fn round(&mut self) -> Result<()> {
        let Some(profile) = self.lease().context("could not lease a profile")? else {
            log(format!("no profile leased to {}", self.settings.pod));
            return Ok(());
        };
        if self.state.profile.as_deref() != Some(profile.id.as_str()) {
            if let Some(old) = self.state.profile.clone() {
                log(format!(
                    "profile {old} left {} for {}",
                    self.settings.pod, profile.id
                ));
                self.reset_volume()?;
            }
            self.state.profile = Some(profile.id.clone());
            self.state.save(&self.settings.dir)?;
        }
        let workspace = Path::new(&profile.workspace);
        let head = workspace
            .join(".git")
            .is_dir()
            .then(|| {
                run(
                    git(&["-C", &profile.workspace, "ls-remote", "origin", "HEAD"]),
                    "git ls-remote",
                )
                .ok()
            })
            .flatten()
            .and_then(|line| line.split_whitespace().next().map(String::from));
        if stopping() || (head.is_some() && head == self.state.last_head) {
            return Ok(());
        }
        let outcome = self.warm(&profile).and_then(|()| {
            if stopping() {
                bail!("asked to stop before publishing {}", profile.id);
            }
            self.publish(&profile)
        });
        if let Err(e) = self.gauges.publish() {
            log(format!("could not write the gauges: {e:#}"));
        }
        outcome
    }

    /// Moves the workspace to `origin/HEAD` and tells whether a file under a
    /// `.bazelignore` directory changed since the commit it was at: Bazel's
    /// inotify watcher skips those directories, so the resumed server only
    /// sees such a change (the local modules reached through
    /// `local_path_override`) when a command stats every file again.
    fn checkout(&self, profile: &WarmProfile) -> Result<bool> {
        let workspace = Path::new(&profile.workspace);
        let before = workspace
            .join(".git")
            .is_dir()
            .then(|| {
                run(
                    git(&["-C", &profile.workspace, "rev-parse", "HEAD"]),
                    "git rev-parse",
                )
                .ok()
            })
            .flatten();
        if !workspace.join(".git").is_dir() {
            let parent = workspace.parent().context("the workspace has no parent")?;
            std::fs::create_dir_all(parent)?;
            std::os::unix::fs::chown(parent, Some(job_user().uid), Some(job_user().gid))?;
            run(
                git(&[
                    "clone",
                    "-q",
                    CLONE_DEPTH,
                    &clone_url(&profile.repo_url),
                    &profile.workspace,
                ]),
                "git clone",
            )?;
        }
        run(
            git(&[
                "-C",
                &profile.workspace,
                "fetch",
                "-q",
                CLONE_DEPTH,
                "origin",
            ]),
            "git fetch",
        )?;
        run(
            git(&[
                "-C",
                &profile.workspace,
                "reset",
                "-q",
                "--hard",
                "origin/HEAD",
            ]),
            "git reset",
        )?;
        let Some(before) = before else {
            return Ok(false);
        };
        let changed = run(
            git(&[
                "-C",
                &profile.workspace,
                "diff",
                "--name-only",
                &before,
                "HEAD",
            ]),
            "git diff",
        )?;
        let ignore = std::fs::read_to_string(workspace.join(".bazelignore")).unwrap_or_default();
        let module = std::fs::read_to_string(workspace.join("MODULE.bazel")).unwrap_or_default();
        let hits = missed_by_watcher(&ignore, &module, changed.lines());
        if let Some(first) = hits.first() {
            log(format!(
                "{} files of ignored local modules changed since {} ({first} ...): the first replay stats every file",
                hits.len(),
                &before[..before.len().min(8)]
            ));
        }
        Ok(!hits.is_empty())
    }

    /// Writes the FerrisRBE token where `ferris-runner get` reads it for the
    /// replays, readable by the job user alone and outside the image.
    fn token_file(&self) -> Result<Option<PathBuf>> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if self.settings.token.is_empty() {
            return Ok(None);
        }
        let file = self.settings.dir.join("ci-token");
        let _ = std::fs::remove_file(&file);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(&file)
            .and_then(|mut out| out.write_all(self.settings.token.as_bytes()))
            .with_context(|| format!("writing {}", file.display()))?;
        std::os::unix::fs::chown(&file, Some(job_user().uid), Some(job_user().gid))?;
        Ok(Some(file))
    }

    /// The servers of `root` that carry variables of this environment no
    /// replay passed on, with those names.
    fn servers_with_producer_env(&self, root: &Path) -> Result<Vec<(PathBuf, Vec<String>)>> {
        let producer = producer_env_names();
        Ok(bazel_server::server_environments(root)?
            .into_iter()
            .map(|(output_base, names)| {
                (
                    output_base,
                    inherited(&names, &producer, &self.settings.replay_env),
                )
            })
            .filter(|(_, names)| !names.is_empty())
            .collect())
    }

    /// Fails before a dump of a server that carries the producer's
    /// environment, which would reach every job.
    fn refuse_producer_env(&self, root: &Path) -> Result<()> {
        if let Some((output_base, names)) = self.servers_with_producer_env(root)?.first() {
            bail!(
                "the Bazel server of {} carries {} from the producer's environment; it is not dumped",
                output_base.display(),
                names.join(", ")
            );
        }
        Ok(())
    }

    /// Replays the profile's command until its server holds the analysis.
    /// `--keep_going`: analysis and execution overlap, so a failing action
    /// would otherwise abort the analysis the jobs need warm. The replay
    /// names the BES, which tells whether it falls in the profile. Bazel runs
    /// as the job user, so the Build Event Protocol file is created for it in
    /// the producer's root-owned directory. The command line is
    /// [`replay_command_line`]'s.
    fn warm(&mut self, profile: &WarmProfile) -> Result<()> {
        let started = Instant::now();
        let stat_everything = self.checkout(profile)?;
        let log_file = self.settings.dir.join("warm.log");
        let bep = self.settings.dir.join("warm.bep.json");
        let token_file = RemovedOnDrop(self.token_file()?);
        let token_file = &token_file.0;
        for replay in 0..REPLAYS {
            std::fs::File::create(&bep)?;
            std::os::unix::fs::chown(&bep, Some(job_user().uid), Some(job_user().gid))?;
            let output = std::fs::File::create(&log_file)?;
            let mut command = replay_bazel(&self.settings.replay_env, token_file.as_deref());
            let mut reporting = vec![
                format!("--build_metadata=FERRIS_PROFILE={}", profile.id),
                "--keep_going".to_string(),
                format!("--remote_download_outputs={}", download_outputs(profile)),
                format!("--build_event_json_file={}", bep.display()),
            ];
            reporting.extend(
                profile
                    .download_regex
                    .iter()
                    .map(|r| format!("--remote_download_regex={r}")),
            );
            reporting.extend(
                self.settings
                    .bes_backend
                    .iter()
                    .map(|b| format!("--bes_backend={b}")),
            );
            if let Some(helper) = &self.settings.credential_helper {
                reporting.extend(credential_helpers(
                    helper,
                    profile,
                    self.settings.bes_backend.as_deref(),
                ));
            }
            command
                .current_dir(&profile.workspace)
                .args(replay_command_line(
                    profile,
                    &reporting,
                    stat_everything && replay == 0,
                ))
                .stdin(Stdio::null())
                .stdout(output.try_clone()?)
                .stderr(output);
            let _ = command.status().context("running bazel")?;
        }
        self.warm_secs = started.elapsed().as_secs_f64();
        let labels = self.labels(&profile.id);
        self.gauges.set(
            "ferris_producer_warm_seconds",
            &labels,
            started.elapsed().as_secs() as f64,
        );
        let events = std::fs::read_to_string(&bep).unwrap_or_default();
        if !analyzed(&events) {
            let text = std::fs::read_to_string(&log_file).unwrap_or_default();
            let tail: Vec<&str> = text.lines().rev().take(30).collect();
            bail!(
                "could not warm {} ({} in {}) in {} s; Bazel ended with:\n{}",
                profile.id,
                profile.command,
                profile.workspace,
                started.elapsed().as_secs(),
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
        log(format!(
            "warmed {} ({} in {}) in {} s",
            profile.id,
            profile.command,
            profile.workspace,
            started.elapsed().as_secs()
        ));
        Ok(())
    }

    fn labels(&self, profile: &str) -> String {
        format!(
            "ordinal=\"{}\",profile=\"{profile}\"",
            self.settings.ordinal
        )
    }

    /// Checkpoints the server with the volume frozen under it and pushes the
    /// snapshot. The state names the image only once the push succeeded.
    fn publish(&mut self, profile: &WarmProfile) -> Result<()> {
        let generation = unix_now();
        let started = Instant::now();
        let (output_base, root) = output_dirs(profile)?;
        let head = run(
            git(&["-C", &profile.workspace, "rev-parse", "HEAD"]),
            "git rev-parse",
        )?;
        std::thread::sleep(self.settings.idle_gc);
        self.refuse_producer_env(&root)?;
        bazel_server::checkpoint_all(&root, Some(&self.settings.scratch), true)?;
        unsafe { libc::sync() };
        let s = &self.settings;
        let pool = volume::Pool::open(&s.dir, &s.pool(), None)?;
        let thin = pool.freeze(&s.work())?;
        bazel_server::remove_dumps(&root);
        let image_name = format!("warm/{}/{generation}", profile.id);
        let previous = self.state.published.as_ref().map(|p| p.image.clone());
        let metadata =
            self.image_metadata(profile, generation, &head, &root, output_base, previous);
        let (dir, snap) = (self.settings.dir.clone(), self.settings.snap());
        self.runtime()?;
        let runtime = self.runtime.as_ref().expect("just created");
        let pushed = pool.activate(&snap, thin).and_then(|device| {
            runtime.block_on(image::push_named(
                &image_name,
                &[image::latest_name(&profile.id)],
                &device,
                &dir,
                metadata,
                None,
                &self.settings.api,
            ))
        });
        let s = &self.settings;
        let cleaned = volume::deactivate(&s.snap()).and_then(|gone| {
            if !gone {
                bail!("{} is still open after the push", s.snap());
            }
            pool.delete(thin)
        });
        if let Err(e) = volume::trim(&s.cache) {
            log(format!("could not trim {}: {e:#}", s.cache.display()));
        }
        let pushed = pushed
            .with_context(|| format!("could not push {} generation {generation}", profile.id))?;
        cleaned?;
        self.state.last_head = Some(head.clone());
        self.announce(profile, generation, &head, started, Some(pushed))
    }

    /// What a job needs to use an image of `profile`, pushed with it, and
    /// `previous`, the generation this one replaces: the leader follows that
    /// chain to collect the chunks of the generations it no longer serves.
    fn image_metadata(
        &self,
        profile: &WarmProfile,
        generation: u64,
        head: &str,
        root: &Path,
        output_base: String,
        previous: Option<String>,
    ) -> BTreeMap<String, String> {
        let mut metadata = BTreeMap::from([
            ("profile".to_string(), profile.id.clone()),
            ("generation".to_string(), generation.to_string()),
            ("commit".to_string(), head.to_string()),
            (
                "cache".to_string(),
                self.settings.cache.display().to_string(),
            ),
            ("workspace".to_string(), profile.workspace.clone()),
            ("output_user_root".to_string(), root.display().to_string()),
            ("output_base".to_string(), output_base),
            (
                "remote_downloads".to_string(),
                download_outputs(profile).to_string(),
            ),
        ]);
        if let Some(previous) = previous {
            metadata.insert("previous".to_string(), previous);
        }
        metadata
    }

    /// Records generation `generation` of `profile` as published and names
    /// it in a lease call, which starts serving it to jobs.
    fn announce(
        &mut self,
        profile: &WarmProfile,
        generation: u64,
        head: &str,
        started: Instant,
        pushed: Option<image::PushReport>,
    ) -> Result<()> {
        let image_name = format!("warm/{}/{generation}", profile.id);
        self.state.published = Some(Published {
            image: image_name.clone(),
            commit: head.to_string(),
            generation: generation.to_string(),
            round: pushed.map(|pushed| RoundReport {
                chunks: pushed.chunks,
                uploaded_chunks: pushed.uploaded_chunks,
                uploaded_bytes: pushed.uploaded_bytes,
                warm_secs: self.warm_secs,
                publish_secs: started.elapsed().as_secs_f64(),
            }),
        });
        self.state.save(&self.settings.dir)?;
        if let Err(e) = self.lease() {
            log(format!(
                "could not announce {image_name}; the next renewal does: {e:#}"
            ));
        }
        log(format!(
            "published {} generation {generation} ({}) in {} s",
            profile.id,
            head.get(..11).unwrap_or(head),
            started.elapsed().as_secs()
        ));
        let labels = self.labels(&profile.id);
        self.gauges.set(
            "ferris_producer_publish_seconds",
            &labels,
            started.elapsed().as_secs() as f64,
        );
        self.gauges.set(
            "ferris_producer_published_timestamp_seconds",
            &labels,
            generation as f64,
        );
        Ok(())
    }

    /// One stateless round: see [`run_once`].
    fn once(&mut self) -> Result<()> {
        let Some((profile, served)) = self
            .lease_with_image()
            .context("could not lease a profile")?
        else {
            log(format!("no profile leased to {}", self.settings.pod));
            return Ok(());
        };
        self.state.profile = Some(profile.id.clone());
        let head = remote_head(&profile)?;
        let latest = base_image_name(served.as_ref(), &profile.id);
        let found = self.runtime()?.block_on(image::metadata_named(&latest));
        let previous = found.as_ref().ok().and_then(generation_name);
        let mut base = match found {
            Ok(metadata)
                if metadata.get("remote_downloads").map(String::as_str)
                    != Some(download_outputs(&profile)) =>
            {
                log(format!(
                    "{latest} holds the outputs of another download mode, warming {} cold",
                    profile.id
                ));
                None
            }
            Ok(metadata) => Some(metadata),
            Err(e) => {
                log(format!(
                    "{latest} not found, warming {} cold: {e:#}",
                    profile.id
                ));
                None
            }
        };
        if let Some(base) = &base {
            if base.get("commit") == Some(&head) {
                let generation = base
                    .get("generation")
                    .and_then(|g| g.parse().ok())
                    .with_context(|| format!("{latest} has no generation"))?;
                return self.announce(&profile, generation, &head, Instant::now(), None);
            }
        }
        let file = self.settings.dir.join("volume.img");
        let pulled = self.settings.dir.join("base.img");
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(&pulled);
        let mut push_base = None;
        if base.is_some() {
            let api = self.settings.api.clone();
            match self
                .runtime()?
                .block_on(image::pull_named(&latest, &pulled, &api, None))
            {
                Ok(_) => match image::clone_image(&pulled, &file) {
                    Ok(true) => push_base = Some(pulled.clone()),
                    Ok(false) => std::fs::rename(&pulled, &file)?,
                    Err(e) => {
                        log(format!(
                            "could not clone {latest}, publishing it whole: {e:#}"
                        ));
                        let _ = std::fs::remove_file(&file);
                        std::fs::rename(&pulled, &file)?;
                    }
                },
                Err(e) => {
                    log(format!(
                        "could not pull {latest}, warming {} cold: {e:#}",
                        profile.id
                    ));
                    let _ = std::fs::remove_file(&pulled);
                    base = None;
                }
            }
        }
        if base.is_none() {
            std::fs::File::create(&file)?.set_len(self.settings.pool_size)?;
        }
        volume::mount_image_rw(
            &file,
            &self.settings.cache,
            (job_user().uid, job_user().gid),
        )?;
        let (_, root) = output_dirs(&profile)?;
        let resumed = base.is_some()
            && match bazel_server::resume_all(
                &root,
                Some(&self.settings.scratch),
                None,
                None,
                false,
            ) {
                Ok(()) => match self.servers_with_producer_env(&root)?.first() {
                    None => true,
                    Some((_, names)) => {
                        log(format!(
                            "the resumed server of {} carries {} from the producer's environment; warming it cold",
                            profile.id,
                            names.join(", ")
                        ));
                        bazel_server::stop_servers(root.parent().unwrap_or(&root));
                        false
                    }
                },
                Err(e) => {
                    log(format!(
                        "could not resume the servers of {}, warming them over the image: {e:#}",
                        profile.id
                    ));
                    false
                }
            };
        if !resumed {
            bazel_server::reserve_pids()?;
        }
        self.warm(&profile)?;
        if stopping() {
            bail!("asked to stop before publishing {}", profile.id);
        }
        let published = self.publish_file(&profile, &root, &file, previous, push_base.as_deref());
        let _ = std::fs::remove_file(&pulled);
        let _ = std::fs::remove_file(image::manifest_path(&pulled));
        published
    }

    /// Dumps the servers, stopping them, and pushes the image file they ran
    /// on, replacing generation `previous`: its blocks keep the layout of the
    /// image it started from, so only the chunks this round wrote are
    /// uploaded. With `base`, the pulled image `file` is a clone of, only
    /// those chunks are read at all.
    fn publish_file(
        &mut self,
        profile: &WarmProfile,
        root: &Path,
        file: &Path,
        previous: Option<String>,
        base: Option<&Path>,
    ) -> Result<()> {
        let generation = unix_now();
        let started = Instant::now();
        let (output_base, _) = output_dirs(profile)?;
        let head = run(
            git(&["-C", &profile.workspace, "rev-parse", "HEAD"]),
            "git rev-parse",
        )?;
        std::thread::sleep(self.settings.idle_gc);
        self.refuse_producer_env(root)?;
        bazel_server::checkpoint_all(root, Some(&self.settings.scratch), false)?;
        reap_orphans();
        unsafe { libc::sync() };
        let cache = self.settings.cache.clone();
        if let Err(e) = volume::trim(&cache) {
            log(format!("could not trim {}: {e:#}", cache.display()));
        }
        volume::unmount_when_free(&cache, UNMOUNT_WAIT)?;
        let image_name = format!("warm/{}/{generation}", profile.id);
        let metadata = self.image_metadata(profile, generation, &head, root, output_base, previous);
        let scratch = self.settings.scratch.clone();
        let api = self.settings.api.clone();
        let pushed = self
            .runtime()?
            .block_on(image::push_named(
                &image_name,
                &[image::latest_name(&profile.id)],
                file,
                &scratch,
                metadata,
                base,
                &api,
            ))
            .with_context(|| format!("could not push {} generation {generation}", profile.id))?;
        let _ = std::fs::remove_file(file);
        self.announce(profile, generation, &head, started, Some(pushed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clone_url_is_the_repository_unless_a_suffix_is_configured() {
        assert_eq!(with_suffix("https://git/acme", None), "https://git/acme");
        assert_eq!(
            with_suffix("https://git/acme", Some(".git".into())),
            "https://git/acme.git"
        );
    }

    #[test]
    fn a_named_helper_must_exist_and_this_binary_wins_over_the_mounted_one_with_a_token() {
        let dir = tempfile::tempdir().unwrap();
        let mounted = dir.path().join("rbe_credential_helper");
        let own = || Ok(PathBuf::from("/usr/local/bin/ferris-runner"));
        let missing = dir.path().join("missing").display().to_string();
        let error = credential_helper(Some(missing), &mounted, true, own).unwrap_err();
        assert!(
            error.to_string().contains("FERRIS_CREDENTIAL_HELPER"),
            "{error}"
        );
        assert_eq!(
            credential_helper(None, &mounted, true, own).unwrap(),
            Some(PathBuf::from("/usr/local/bin/ferris-runner"))
        );
        assert_eq!(credential_helper(None, &mounted, false, own).unwrap(), None);
        std::fs::write(&mounted, "").unwrap();
        assert_eq!(
            credential_helper(None, &mounted, true, own).unwrap(),
            Some(PathBuf::from("/usr/local/bin/ferris-runner"))
        );
        assert_eq!(
            credential_helper(None, &mounted, false, own).unwrap(),
            Some(mounted.clone())
        );
        assert_eq!(
            credential_helper(
                Some(mounted.display().to_string()),
                Path::new("/nope"),
                false,
                own
            )
            .unwrap(),
            Some(mounted.clone())
        );
    }

    #[test]
    fn the_replays_pass_on_only_the_listed_names() {
        let names = replay_env_names(Some("HTTPS_PROXY, NO_PROXY,PATH".into()));
        assert_eq!(
            names,
            [
                "LANG",
                "LC_ALL",
                "LC_CTYPE",
                "PATH",
                "TMPDIR",
                "TZ",
                "HTTPS_PROXY",
                "NO_PROXY"
            ]
        );
        assert_eq!(replay_env_names(None), REPLAY_ENV);
    }

    #[test]
    fn a_server_carries_what_came_from_the_producer_and_no_replay_passed() {
        let names = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let producer = names(&[
            "PATH",
            "HOME",
            "FERRIS_GIT_TOKEN",
            "RBE_CI_TOKEN",
            "POD_NAME",
            "PWD",
            "SHLVL",
            "_",
        ]);
        let passed = replay_env_names(None);
        let clean = names(&[
            "PATH",
            "HOME",
            "USER",
            "GITLAB_CI",
            "BAZELISK_SKIP_WRAPPER",
            TOKEN_FILE_VAR,
            "PWD",
            "SHLVL",
            "_",
        ]);
        assert!(inherited(&clean, &producer, &passed).is_empty());
        let resumed = names(&[
            "PATH",
            "RBE_CI_TOKEN",
            "FERRIS_GIT_TOKEN",
            "POD_NAME",
            "BAZEL_REAL",
        ]);
        assert_eq!(
            inherited(&resumed, &producer, &passed),
            ["FERRIS_GIT_TOKEN", "POD_NAME", "RBE_CI_TOKEN"]
        );
    }

    #[test]
    fn the_job_user_defaults_to_podman_and_takes_the_environment() {
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            }
        };
        assert_eq!(
            JobUser::from_lookup(lookup(&[])).unwrap(),
            JobUser {
                name: "podman".into(),
                home: "/home/podman".into(),
                uid: 1000,
                gid: 1000,
            }
        );
        assert_eq!(
            JobUser::from_lookup(lookup(&[
                ("FERRIS_JOB_USER", "runner"),
                ("FERRIS_JOB_UID", "1001")
            ]))
            .unwrap(),
            JobUser {
                name: "runner".into(),
                home: "/home/runner".into(),
                uid: 1001,
                gid: 1000,
            }
        );
        assert_eq!(
            JobUser::from_lookup(lookup(&[
                ("FERRIS_JOB_HOME", "/work"),
                ("FERRIS_JOB_GID", "121")
            ]))
            .unwrap()
            .home,
            "/work"
        );
        let error = JobUser::from_lookup(lookup(&[("FERRIS_JOB_GID", "docker")])).unwrap_err();
        assert!(format!("{error:#}").contains("FERRIS_JOB_GID"), "{error:#}");
    }

    #[test]
    fn sigterm_cuts_the_pause_between_rounds_short() {
        assert!(pause(Duration::from_millis(10)));
        stop_on_signals().unwrap();
        unsafe { libc::raise(libc::SIGTERM) };
        assert!(stopping());
        let started = Instant::now();
        assert!(!pause(Duration::from_secs(60)));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_round_starts_from_the_image_the_leader_serves_or_the_alias() {
        let served = Published {
            image: "warm/p/1793952671".to_string(),
            commit: "c".to_string(),
            generation: "1793952671".to_string(),
            round: None,
        };
        assert_eq!(base_image_name(Some(&served), "p"), "warm/p/1793952671");
        assert_eq!(base_image_name(None, "p"), "warm/p/latest");
    }

    #[test]
    fn the_image_a_round_replaces_is_named_by_its_generation_not_the_alias() {
        let metadata = BTreeMap::from([
            ("profile".to_string(), "p".to_string()),
            ("generation".to_string(), "1793952671".to_string()),
        ]);
        assert_eq!(
            generation_name(&metadata).as_deref(),
            Some("warm/p/1793952671")
        );
        assert_eq!(generation_name(&BTreeMap::new()), None);
    }

    #[test]
    fn a_replay_is_warm_once_a_top_level_target_is_configured() {
        let configured = r#"{"id":{"started":{}},"started":{"command":"build"}}
{"id":{"targetConfigured":{"label":"//a:b"}},"configured":{"targetKind":"genrule rule"}}"#;
        let aborted = r#"{"id":{"started":{}},"started":{"command":"build"}}
{"id":{"targetConfigured":{"label":"//a:b"}},"aborted":{"reason":"ANALYSIS_FAILURE"}}"#;
        assert!(analyzed(configured));
        assert!(!analyzed(aborted));
        assert!(!analyzed(""));
    }

    #[test]
    fn a_replay_ignores_the_rc_files_and_passes_every_shaping_option() {
        let profile: WarmProfile = serde_json::from_value(serde_json::json!({
            "id": "p",
            "workspace": "/w",
            "startup_options": ["--output_base=/ob", "--host_jvm_args=-Xmx6g"],
            "command": "build",
            "args": ["--platforms=//p", "--", "//...", "-//x/..."],
            "options": ["--incompatible_strict_action_env", "--platforms=//p", "--@r//:s=1"],
            "replayed": ["--watchfs"],
            "builds": 1,
            "jobs": {}
        }))
        .unwrap();
        assert_eq!(
            replay_command_line(&profile, &["--keep_going".to_string()], false),
            [
                "--ignore_all_rc_files",
                "--output_base=/ob",
                "--host_jvm_args=-Xmx6g",
                "build",
                "--keep_going",
                "--incompatible_strict_action_env",
                "--platforms=//p",
                "--@r//:s=1",
                "--watchfs",
                "--",
                "//...",
                "-//x/...",
            ]
        );
        let sweep = replay_command_line(&profile, &[], true);
        assert_eq!(
            &sweep[sweep.len() - 5..],
            ["--watchfs", "--nowatchfs", "--", "//...", "-//x/..."],
            "the sweep overrides the replayed --watchfs"
        );
    }

    #[test]
    fn the_watcher_misses_only_the_ignored_local_modules() {
        let ignore = "# local modules\nbazel/kubernetes\nbazel/rules_pio/\nnode_modules/\ntools/coder\n\n.git\n";
        let module = r#"
bazel_dep(name = "bazel_kubernetes", version = "0.0.0")
local_path_override(
    module_name = "bazel_kubernetes",
    path = "bazel/kubernetes",
)
local_path_override(module_name = "rules_pio", path = "bazel/rules_pio/")
local_path_override(
    module_name = "rules_watched",
    path = "bazel/watched",
)
"#;
        let changed = [
            "bazel/kubernetes/templates/realm/postgres.yml.tpl",
            "bazel/kubernetes2/x",
            "bazel/rules_pio/defs.bzl",
            "bazel/watched/defs.bzl",
            "node_modules/a/b.js",
            "tools/coder/packages/core/src/index.ts",
            "deploy/apps/home/postgres.yml",
            "bazel/kubernetes",
        ];
        assert_eq!(
            missed_by_watcher(ignore, module, changed.into_iter()),
            [
                "bazel/kubernetes/templates/realm/postgres.yml.tpl",
                "bazel/rules_pio/defs.bzl",
                "bazel/kubernetes",
            ]
        );
        assert!(missed_by_watcher("", module, changed.into_iter()).is_empty());
        assert!(missed_by_watcher(ignore, "", changed.into_iter()).is_empty());
    }

    #[test]
    fn a_replay_authenticates_to_the_hosts_it_talks_to_only() {
        let profile: WarmProfile = serde_json::from_value(serde_json::json!({
            "id": "p",
            "workspace": "/w",
            "startup_options": [],
            "command": "build",
            "args": [],
            "options": [
                "--remote_cache=grpc://ferris-data.ferris.svc.cluster.local:9094",
                "--remote_executor=grpc://ferris.ferris.svc.cluster.local:9094",
                "--downloader_config=bazel_downloader.cfg",
            ],
            "builds": 1,
            "jobs": {}
        }))
        .unwrap();
        assert_eq!(
            credential_helpers(
                Path::new("/etc/rbe/helper"),
                &profile,
                Some("grpc://ferris.ferris.svc.cluster.local:9094"),
            ),
            [
                "--credential_helper=ferris-data.ferris.svc.cluster.local=/etc/rbe/helper",
                "--credential_helper=ferris.ferris.svc.cluster.local=/etc/rbe/helper",
            ]
        );
        assert_eq!(
            endpoint_host("localhost:9094").as_deref(),
            Some("localhost")
        );
        assert_eq!(endpoint_host("grpcs://h/x").as_deref(), Some("h"));
        assert_eq!(endpoint_host(""), None);
    }

    #[test]
    fn the_state_falls_back_to_the_scripts_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("profile-id"), "abc\n").unwrap();
        std::fs::write(dir.path().join("last-head"), "0123\n").unwrap();
        std::fs::write(
            dir.path().join("published.json"),
            r#"{"image":"warm/abc/1","generation":"1","commit":"0123"}"#,
        )
        .unwrap();
        let state = State::load(dir.path()).unwrap();
        assert_eq!(state.profile.as_deref(), Some("abc"));
        assert_eq!(state.last_head.as_deref(), Some("0123"));
        assert_eq!(state.published.as_ref().unwrap().image, "warm/abc/1");
        state.save(dir.path()).unwrap();
        std::fs::remove_file(dir.path().join("profile-id")).unwrap();
        assert_eq!(State::load(dir.path()).unwrap(), state);
    }

    #[test]
    fn startup_values_take_the_last_occurrence() {
        let profile: WarmProfile = serde_json::from_value(serde_json::json!({
            "id": "p",
            "workspace": "/w",
            "startup_options": ["--output_base=/a", "--output_user_root=/r", "--output_base=/b"],
            "command": "build",
            "args": [],
            "options": [],
            "builds": 1,
            "jobs": {}
        }))
        .unwrap();
        assert_eq!(
            startup_value(&profile, "output_base").as_deref(),
            Some("/b")
        );
        assert_eq!(
            startup_value(&profile, "output_user_root").as_deref(),
            Some("/r")
        );
        assert_eq!(startup_value(&profile, "install_base"), None);
    }
}
