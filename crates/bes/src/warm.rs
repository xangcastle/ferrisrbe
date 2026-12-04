//! Warm profiles: the Bazel servers worth keeping warm for CI jobs, learned
//! from the builds this server recorded.
//!
//! A restored Bazel server serves an invocation only when the client would
//! have connected to it and kept its analysis: the same Bazel binary,
//! workspace and startup options (or the client starts another server), and
//! the same command options that shape the configuration (or Bazel discards
//! the analysis cache). Invocations that agree on those form one profile;
//! options that only report, connect or label are left out of it.
//!
//! Jobs are told apart by their `JOB_NAME` build metadata, per tenant and
//! repository. For each job the newest `sample` finished builds in the window
//! are read and classified, and the job's whole count is spread over its
//! profiles in the sampled proportions. Builds without `JOB_NAME` (laptops,
//! the producers themselves) are not jobs and are ignored, and so are those
//! without `REPO_URL`: no producer can clone their workspace, and a tool that
//! takes `JOB_NAME` from the environment outside CI (aspect-cli with
//! `GITLAB_CI` in an agent sandbox) would otherwise hand a CI job's profile an
//! empty repository and take it off the producers.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::models::{BuildInputs, BuildListItem, BuildStatus};
use crate::storage::BesStorage;
pub use rbe_core::warm_protocol::{WarmProfile, Warmed};

/// The build metadata key that names the CI job of an invocation.
pub const JOB_NAME_KEY: &str = "JOB_NAME";

/// The build metadata key a producer sets to the profile it replays.
pub const PRODUCER_KEY: &str = "FERRIS_PROFILE";

/// Command options that only report, connect, label, tune throughput, pick
/// the outputs to request or parametrize a requested aspect: two invocations
/// that differ in them reuse one warm server and its analysis. None of them is
/// a configuration option, so Bazel keeps its analysis cache across them;
/// `--stamp` is one and stays shaping. `--config` is in Bazel's canonical
/// command line next to the options it stands for, so it tells nothing they do
/// not; the replay reads no rc file that would define it, and Bazel refuses a
/// name it does not know.
const UNSHAPING_OPTIONS: &[&str] = &[
    "announce_rc",
    "aspects_parameters",
    "build_metadata",
    "build_request_id",
    "color",
    "config",
    "credential_helper",
    "curses",
    "experimental_check_output_files",
    "experimental_remote_require_cached",
    "explain",
    "grpc_keepalive_time",
    "heap_dump_on_oom",
    "invocation_id",
    "isatty",
    "jobs",
    "keep_going",
    "loading_phase_threads",
    "local_resources",
    "profile",
    "progress_report_interval",
    "remote_grpc_log",
    "remote_local_fallback",
    "remote_retries",
    "remote_timeout",
    "remote_upload_local_results",
    "slim_profile",
    "symlink_prefix",
    "target_pattern_file",
    "terminal_columns",
    "test_output",
    "test_summary",
    "tool_tag",
    "verbose_failures",
    "verbose_explanations",
    "workspace_status_command",
];

/// Options that do not shape the analysis either, so they never split a
/// profile, but that the replay has to pass because the server dumped
/// afterwards must carry what they set up: `--watchfs` creates the file
/// watcher whose events spare a resumed server the stat of every file, and
/// `--experimental_remote_cache_ttl` stamps every remote output the replay
/// learns of with how long a job may trust it without asking the action
/// cache again; with Bazel's default of 3 h, every job that resumed an older
/// generation re-checked each of its actions. `--output_groups` picks the
/// actions a build runs: without it the lint replay analyzed the aspects but
/// never ran their actions, and every job ran the ~1450 of them again (remote
/// cache hits, reports downloaded) because the action cache it resumed had
/// no entry for them. `--lockfile_mode` is a precomputed value the module
/// resolution depends on: a server dumped under one mode and resumed under
/// another re-resolves bzlmod on every command, 449 registry files and 3 s per
/// job when the jobs pass `error` and the replay passed the default. The
/// first two and the last come from the rc files, so from the canonical
/// command line; `--output_groups` from the explicit one.
const REPLAYED_OPTIONS: &[&str] = &[
    "watchfs",
    "experimental_remote_cache_ttl",
    "output_groups",
    "lockfile_mode",
];

/// Families of [`UNSHAPING_OPTIONS`]: the Build Event Service and its files,
/// execution logs, profiling, output download and progress display.
const UNSHAPING_PREFIXES: &[&str] = &[
    "bes_",
    "build_event_",
    "execution_log_",
    "experimental_build_event_",
    "experimental_profile_",
    "remote_download_",
    "show_",
];

/// Startup options derived from another one, so they never tell two servers
/// apart on their own.
const DERIVED_STARTUP_OPTIONS: &[&str] = &["failure_detail_out"];

/// Query of `GET /api/warm-profiles` and the `rbe_warm_profiles` tool.
#[derive(Debug, Clone, Deserialize)]
pub struct WarmQuery {
    /// Builds started within this many hours count.
    #[serde(default = "default_hours")]
    pub hours: u64,
    /// Builds read per job to classify it.
    #[serde(default = "default_sample")]
    pub sample: usize,
    /// Jobs with fewer builds in the window are left out.
    #[serde(default = "default_min_builds")]
    pub min_builds: usize,
}

fn default_hours() -> u64 {
    24
}

fn default_sample() -> usize {
    20
}

fn default_min_builds() -> usize {
    5
}

impl Default for WarmQuery {
    fn default() -> Self {
        Self {
            hours: default_hours(),
            sample: default_sample(),
            min_builds: default_min_builds(),
        }
    }
}

/// The warm profiles of the window, most used first, and how each job
/// spreads over them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WarmProfiles {
    pub window_hours: u64,
    pub profiles: Vec<WarmProfile>,
    pub jobs: Vec<WarmJob>,
}

/// One CI job: its builds in the window and the share of them each profile
/// served in the sample.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct WarmJob {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tenant: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repo_url: String,
    pub builds: u64,
    pub sampled: usize,
    /// Profile id to the fraction of the sampled builds it served.
    pub profiles: BTreeMap<String, f64>,
}

/// A sampled build of one job, with what it reported.
#[derive(Debug, Clone)]
pub struct Sample {
    pub build: BuildListItem,
    pub inputs: BuildInputs,
}

/// A job of the window: the builds it ran and the ones read to classify it.
#[derive(Debug, Clone)]
pub struct JobBuilds {
    pub name: String,
    pub tenant: String,
    pub repo_url: String,
    pub builds: u64,
    pub samples: Vec<Sample>,
}

/// The warm profiles of the builds `visible` admits, from `storage`.
pub async fn warm_profiles(
    storage: &BesStorage,
    query: &WarmQuery,
    visible: impl Fn(&BuildListItem) -> bool,
) -> Result<WarmProfiles> {
    let since = Utc::now() - Duration::hours(query.hours as i64);
    let mut jobs: BTreeMap<(String, String, String), Vec<BuildListItem>> = BTreeMap::new();
    let mut replays: BTreeMap<String, BuildListItem> = BTreeMap::new();
    for build in storage.list_builds().await? {
        if !visible(&build) || !started_after(&build, since) {
            continue;
        }
        if let Some(id) = build.metadata.get(PRODUCER_KEY) {
            if build.status != BuildStatus::InProgress && !replays.contains_key(id) {
                replays.insert(id.clone(), build.clone());
            }
            continue;
        }
        let Some(name) = build.metadata.get(JOB_NAME_KEY).cloned() else {
            continue;
        };
        let Some(repo_url) = build
            .metadata
            .get("REPO_URL")
            .filter(|url| !url.is_empty())
            .cloned()
        else {
            continue;
        };
        jobs.entry((build.tenant.clone(), repo_url, name))
            .or_default()
            .push(build);
    }
    let mut sampled = Vec::new();
    for ((tenant, repo_url, name), builds) in jobs {
        if builds.len() < query.min_builds {
            continue;
        }
        let mut samples = Vec::new();
        for build in builds
            .iter()
            .filter(|b| b.status != BuildStatus::InProgress)
            .take(query.sample)
        {
            if let Some(inputs) = storage.get_build_inputs(&build.invocation_id).await? {
                samples.push(Sample {
                    build: build.clone(),
                    inputs,
                });
            }
        }
        sampled.push(JobBuilds {
            name,
            tenant,
            repo_url,
            builds: builds.len() as u64,
            samples,
        });
    }
    let mut profiles = classify(query.hours, sampled);
    for profile in &mut profiles.profiles {
        let Some(build) = replays.get(&profile.id) else {
            continue;
        };
        let Some(inputs) = storage.get_build_inputs(&build.invocation_id).await? else {
            continue;
        };
        profile.warmed = Some(replay_of(profile, build, inputs));
    }
    Ok(profiles)
}

/// What `build`, a producer's replay of `profile`, warmed.
pub fn replay_of(profile: &WarmProfile, build: &BuildListItem, inputs: BuildInputs) -> Warmed {
    let replay = JobBuilds {
        name: String::new(),
        tenant: profile.tenant.clone(),
        repo_url: profile.repo_url.clone(),
        builds: 1,
        samples: vec![],
    };
    let sample = Sample {
        build: build.clone(),
        inputs,
    };
    Warmed {
        invocation_id: build.invocation_id.clone(),
        start_time: build.start_time.clone(),
        replays: profile_of(&replay, &sample).id == profile.id,
    }
}

fn started_after(build: &BuildListItem, since: DateTime<Utc>) -> bool {
    build
        .start_time
        .as_deref()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .is_some_and(|t| t >= since)
}

/// Groups the sampled builds of `jobs` into profiles. Samples come newest
/// first, so each profile replays the newest build it saw.
pub fn classify(window_hours: u64, jobs: Vec<JobBuilds>) -> WarmProfiles {
    let mut profiles: HashMap<String, WarmProfile> = HashMap::new();
    let mut weights: HashMap<String, f64> = HashMap::new();
    let mut job_shares = Vec::new();
    for job in jobs {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for sample in &job.samples {
            let profile = profile_of(&job, sample);
            *counts.entry(profile.id.clone()).or_default() += 1;
            match profiles.entry(profile.id.clone()) {
                Entry::Occupied(mut kept) => merge_replay(kept.get_mut(), &profile),
                Entry::Vacant(slot) => {
                    slot.insert(profile);
                }
            }
        }
        let sampled = job.samples.len();
        let mut shares = BTreeMap::new();
        for (id, count) in counts {
            let share = count as f64 / sampled as f64;
            let estimated = job.builds as f64 * share;
            *weights.entry(id.clone()).or_default() += estimated;
            if let Some(profile) = profiles.get_mut(&id) {
                *profile.jobs.entry(job.name.clone()).or_default() += estimated.round() as u64;
            }
            shares.insert(id, share);
        }
        job_shares.push(WarmJob {
            name: job.name,
            tenant: job.tenant,
            repo_url: job.repo_url,
            builds: job.builds,
            sampled,
            profiles: shares,
        });
    }
    let mut profiles: Vec<WarmProfile> = profiles
        .into_values()
        .map(|mut profile| {
            profile.builds = weights.get(&profile.id).copied().unwrap_or(0.0).round() as u64;
            profile
        })
        .collect();
    profiles.sort_by(|a, b| b.builds.cmp(&a.builds).then_with(|| a.id.cmp(&b.id)));
    job_shares.sort_by(|a, b| b.builds.cmp(&a.builds).then_with(|| a.name.cmp(&b.name)));
    WarmProfiles {
        window_hours,
        profiles,
        jobs: job_shares,
    }
}

/// The profile of one sampled build. Its id hashes the shaping options as a
/// set: the phases of one CI job pass the same options in different orders,
/// and some twice, and Bazel analyzes them all the same.
fn profile_of(job: &JobBuilds, sample: &Sample) -> WarmProfile {
    let inputs = &sample.inputs;
    let bazel = inputs
        .command_line
        .iter()
        .find_map(|arg| arg.strip_prefix("--binary_path="))
        .unwrap_or_default()
        .to_string();
    let startup_options: Vec<String> = inputs
        .startup_options
        .iter()
        .filter(|o| !DERIVED_STARTUP_OPTIONS.contains(&option_name(o)))
        .cloned()
        .collect();
    let options: Vec<String> = inputs
        .options
        .iter()
        .chain(&inputs.starlark_options)
        .filter(|o| shapes_analysis(o))
        .cloned()
        .collect();
    let mut hasher = Sha256::new();
    for part in [
        &job.tenant,
        &sample.build.workspace,
        &bazel,
        &sample.build.command,
    ] {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    let mut shaping = options.clone();
    shaping.sort();
    shaping.dedup();
    for option in startup_options
        .iter()
        .chain([&String::new()])
        .chain(&shaping)
    {
        hasher.update(option.as_bytes());
        hasher.update([0]);
    }
    let mut args: Vec<String> = inputs
        .explicit_options
        .iter()
        .cloned()
        .chain(inputs.starlark_options.iter().map(|o| as_typed(o)))
        .filter(|o| shapes_analysis(o))
        .collect();
    args.push("--".to_string());
    args.extend(sample.build.pattern.iter().cloned());
    WarmProfile {
        id: hex::encode(&hasher.finalize()[..8]),
        tenant: job.tenant.clone(),
        repo_url: job.repo_url.clone(),
        workspace: sample.build.workspace.clone(),
        bazel,
        startup_options,
        command: sample.build.command.clone(),
        args,
        options: options.iter().map(|o| as_typed(o)).collect(),
        download_outputs: download_outputs(&inputs.options),
        download_regex: download_regex(&inputs.options),
        replayed: inputs
            .options
            .iter()
            .filter(|o| is_replayed(o))
            .cloned()
            .collect(),
        builds: 0,
        jobs: BTreeMap::new(),
        warmed: None,
    }
}

/// A Starlark setting from the canonical command line as it has to be typed.
/// The canonical form renders a list setting as `[a, b, c]`, which Bazel would
/// parse back as the elements `[a`, ` b` and ` c]`; a `string_list` takes it
/// typed as `a,b,c`. A `repeatable` list is rendered the same way and cannot
/// be told apart, so its elements are replayed joined too.
fn as_typed(option: &str) -> String {
    match option.split_once('=') {
        Some((name, value)) if value.starts_with('[') && value.ends_with(']') => {
            let elements = &value[1..value.len() - 1];
            format!(
                "{name}={}",
                elements.split(", ").collect::<Vec<_>>().join(",")
            )
        }
        _ => option.to_string(),
    }
}

/// The `--remote_download_outputs` mode `options` resolve to, the last one
/// winning; Bazel's default, `toplevel`, without any.
fn download_outputs(options: &[String]) -> String {
    let mut mode = "toplevel";
    for option in options {
        let option = option.trim_start_matches('-');
        mode = match option {
            "remote_download_minimal" => "minimal",
            "remote_download_toplevel" => "toplevel",
            "remote_download_all" => "all",
            _ => match option.strip_prefix("remote_download_outputs=") {
                Some(value) => value,
                None => continue,
            },
        };
    }
    mode.to_string()
}

fn download_regex(options: &[String]) -> Vec<String> {
    let mut regexes: Vec<String> = Vec::new();
    for regex in options.iter().filter_map(|o| {
        o.trim_start_matches('-')
            .strip_prefix("remote_download_regex=")
    }) {
        if !regexes.iter().any(|r| r == regex) {
            regexes.push(regex.to_string());
        }
    }
    regexes
}

fn download_rank(mode: &str) -> u8 {
    match mode {
        "minimal" => 0,
        "all" => 2,
        _ => 1,
    }
}

/// `--name=value`, `--name` and `--noname` all name `name` when it is listed;
/// otherwise the name as written.
fn option_name(option: &str) -> &str {
    let name = option.trim_start_matches('-');
    let name = name.split_once('=').map_or(name, |(name, _)| name);
    match name.strip_prefix("no") {
        Some(bare) if is_unshaping(bare) || DERIVED_STARTUP_OPTIONS.contains(&bare) => bare,
        _ => name,
    }
}

fn is_unshaping(name: &str) -> bool {
    UNSHAPING_OPTIONS.contains(&name)
        || REPLAYED_OPTIONS.contains(&name)
        || UNSHAPING_PREFIXES.iter().any(|p| name.starts_with(p))
}

fn is_replayed(option: &str) -> bool {
    REPLAYED_OPTIONS.contains(&option_name(option))
}

fn shapes_analysis(option: &str) -> bool {
    !is_unshaping(option_name(option)) && !is_client_aspect(option)
}

/// An aspect the Aspect CLI writes into `@bazel_tools` for one invocation,
/// named after a hash of its source: a replay cannot load it, and requesting
/// an aspect leaves the configuration and the analysis cache alone.
fn is_client_aspect(option: &str) -> bool {
    option_name(option) == "aspects"
        && option.split_once('=').is_some_and(|(_, value)| {
            value
                .trim_start_matches('@')
                .starts_with("bazel_tools//aspect_")
        })
}

/// Keeps the mode that downloads most and every regex and replayed option
/// of both profiles.
fn merge_replay(profile: &mut WarmProfile, other: &WarmProfile) {
    if download_rank(&other.download_outputs) > download_rank(&profile.download_outputs) {
        profile.download_outputs = other.download_outputs.clone();
    }
    for regex in &other.download_regex {
        if !profile.download_regex.contains(regex) {
            profile.download_regex.push(regex.clone());
        }
    }
    for option in &other.replayed {
        if !profile.replayed.contains(option) {
            profile.replayed.push(option.clone());
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn sample(command: &str, startup: &[&str], options: &[&str], pattern: &[&str]) -> Sample {
        let strings = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        Sample {
            build: serde_json::from_value(serde_json::json!({
                "invocation_id": "id",
                "command": command,
                "workspace": "/ws",
                "duration_ms": 0,
                "status": "success",
                "total_actions": 0,
                "cached_actions": 0,
                "remote_cache_hits": 0,
                "local_actions": 0,
                "failed_actions": 0,
                "errors": [],
                "pattern": pattern,
            }))
            .unwrap(),
            inputs: BuildInputs {
                command_line: vec![
                    command.to_string(),
                    "--binary_path=/bin/bazel-8".to_string(),
                ],
                startup_options: strings(startup),
                options: strings(options),
                explicit_options: strings(options),
                ..Default::default()
            },
        }
    }

    fn from_rc(mut sample: Sample, options: &[&str]) -> Sample {
        let rc = options.iter().map(|o| o.to_string());
        sample.inputs.options.splice(0..0, rc);
        sample
    }

    fn with_starlark(mut sample: Sample, settings: &[&str]) -> Sample {
        sample.inputs.starlark_options = settings.iter().map(|s| s.to_string()).collect();
        sample
    }

    #[test]
    fn a_profile_replays_the_starlark_settings_of_its_build() {
        let build = with_starlark(
            sample("build", &[], &["--platforms=//p:linux"], &["//..."]),
            &["--@@rules_python+//python/config_settings:bootstrap_impl=script"],
        );
        let profile = profile_of(&job("quality:build", 1, vec![]), &build);
        assert_eq!(
            profile.args,
            [
                "--platforms=//p:linux",
                "--@@rules_python+//python/config_settings:bootstrap_impl=script",
                "--",
                "//...",
            ]
        );
    }

    #[test]
    fn a_profile_replays_a_list_setting_as_typed_not_as_rendered() {
        let build = with_starlark(
            sample("build", &[], &["--platforms=//p:linux"], &["//..."]),
            &["--@@rules_apple+//apple:action_env=[DEVELOPER_DIR=x/Developer, PATH=x/bin:/bin, MODE=relaxed]"],
        );
        let profile = profile_of(&job("quality:build", 1, vec![]), &build);
        assert_eq!(
            profile.args,
            [
                "--platforms=//p:linux",
                "--@@rules_apple+//apple:action_env=DEVELOPER_DIR=x/Developer,PATH=x/bin:/bin,MODE=relaxed",
                "--",
                "//...",
            ]
        );
    }

    #[test]
    fn the_replayed_options_carry_a_list_setting_as_typed() {
        let build = with_starlark(
            sample("build", &[], &["--platforms=//p:linux"], &["//..."]),
            &["--@@rules_apple+//apple:action_env=[A=1, B=2]"],
        );
        let profile = profile_of(&job("quality:build", 1, vec![]), &build);
        assert!(profile
            .options
            .contains(&"--@@rules_apple+//apple:action_env=A=1,B=2".to_string()));
    }

    #[test]
    fn a_list_setting_rendered_twice_is_another_profile() {
        let typed = with_starlark(
            sample("build", &[], &["--platforms=//p:linux"], &["//..."]),
            &["--@@rules_apple+//apple:action_env=[A=1, B=2]"],
        );
        let rendered_twice = with_starlark(
            sample("build", &[], &["--platforms=//p:linux"], &["//..."]),
            &["--@@rules_apple+//apple:action_env=[[A=1,  B=2]]"],
        );
        let job = job("quality:build", 1, vec![]);
        assert_ne!(
            profile_of(&job, &rendered_twice).id,
            profile_of(&job, &typed).id
        );
    }

    #[test]
    fn the_order_and_repeats_of_the_options_do_not_split_a_profile() {
        let job = job("deploy", 1, vec![]);
        let change_detection = sample(
            "build",
            &[],
            &[
                "--nostamp",
                "--build_runfile_links",
                "--remote_executor=grpc://rbe:9094",
                "--remote_executor=grpc://rbe:9094",
            ],
            &["//..."],
        );
        let checksum = sample(
            "build",
            &[],
            &[
                "--build_runfile_links",
                "--nostamp",
                "--remote_executor=grpc://rbe:9094",
            ],
            &["//..."],
        );
        assert_eq!(
            profile_of(&job, &change_detection).id,
            profile_of(&job, &checksum).id
        );
        assert_eq!(
            profile_of(&job, &change_detection).args,
            [
                "--nostamp",
                "--build_runfile_links",
                "--remote_executor=grpc://rbe:9094",
                "--remote_executor=grpc://rbe:9094",
                "--",
                "//...",
            ],
            "the replay keeps the options as the build typed them"
        );
    }

    #[test]
    fn watchfs_does_not_split_a_profile_but_its_replay_passes_it() {
        let profiles = classify(
            24,
            vec![job(
                "quality:build",
                10,
                vec![
                    from_rc(
                        sample("build", LINT, &["--nostamp"], &["//..."]),
                        &["--watchfs"],
                    ),
                    sample("build", LINT, &["--nostamp"], &["//..."]),
                ],
            )],
        );
        assert_eq!(profiles.profiles.len(), 1);
        let profile = &profiles.profiles[0];
        assert_eq!(profile.options, ["--nostamp"]);
        assert_eq!(profile.args, ["--nostamp", "--", "//..."]);
        assert_eq!(profile.replayed, ["--watchfs"]);
        let job = job("quality:build", 1, vec![]);
        let off = from_rc(
            sample("build", LINT, &["--nostamp"], &["//..."]),
            &["--nowatchfs"],
        );
        assert_eq!(profile_of(&job, &off).id, profile.id);
        assert_eq!(profile_of(&job, &off).replayed, ["--nowatchfs"]);
    }

    #[test]
    fn the_remote_cache_ttl_does_not_split_a_profile_but_its_replay_passes_it() {
        let profiles = classify(
            24,
            vec![job(
                "quality:build",
                10,
                vec![
                    from_rc(
                        sample("build", LINT, &["--nostamp"], &["//..."]),
                        &["--experimental_remote_cache_ttl=72h"],
                    ),
                    sample("build", LINT, &["--nostamp"], &["//..."]),
                ],
            )],
        );
        assert_eq!(profiles.profiles.len(), 1);
        let profile = &profiles.profiles[0];
        assert_eq!(profile.options, ["--nostamp"]);
        assert_eq!(profile.replayed, ["--experimental_remote_cache_ttl=72h"]);
    }

    #[test]
    fn the_output_groups_do_not_split_a_profile_but_the_replay_builds_them() {
        let profiles = classify(
            24,
            vec![job(
                "quality:lint",
                10,
                vec![
                    sample(
                        "build",
                        LINT,
                        &["--nostamp", "--output_groups=rules_lint_machine"],
                        &["//..."],
                    ),
                    sample("build", LINT, &["--nostamp"], &["//..."]),
                ],
            )],
        );
        assert_eq!(profiles.profiles.len(), 1);
        let profile = &profiles.profiles[0];
        assert_eq!(profile.options, ["--nostamp"]);
        assert_eq!(profile.replayed, ["--output_groups=rules_lint_machine"]);
    }

    #[test]
    fn the_lockfile_mode_does_not_split_a_profile_but_the_replay_passes_it() {
        let profiles = classify(
            24,
            vec![job(
                "quality:build",
                10,
                vec![
                    from_rc(
                        sample("build", LINT, &["--nostamp"], &["//..."]),
                        &["--lockfile_mode=error"],
                    ),
                    sample("build", LINT, &["--nostamp"], &["//..."]),
                ],
            )],
        );
        assert_eq!(profiles.profiles.len(), 1);
        let profile = &profiles.profiles[0];
        assert_eq!(profile.options, ["--nostamp"]);
        assert_eq!(profile.replayed, ["--lockfile_mode=error"]);
    }

    #[test]
    fn skipping_the_output_file_check_does_not_split_a_profile() {
        let profiles = classify(
            24,
            vec![job(
                "quality:build",
                10,
                vec![
                    from_rc(
                        sample("build", LINT, &["--nostamp"], &["//..."]),
                        &["--noexperimental_check_output_files"],
                    ),
                    sample("build", LINT, &["--nostamp"], &["//..."]),
                ],
            )],
        );
        assert_eq!(profiles.profiles.len(), 1);
        assert_eq!(profiles.profiles[0].options, ["--nostamp"]);
        assert!(profiles.profiles[0].replayed.is_empty());
    }

    #[test]
    fn explaining_a_build_does_not_split_a_profile() {
        let profiles = classify(
            24,
            vec![job(
                "quality:lint",
                10,
                vec![
                    sample(
                        "build",
                        LINT,
                        &[
                            "--nostamp",
                            "--explain=/tmp/explain.txt",
                            "--verbose_explanations",
                        ],
                        &["//..."],
                    ),
                    sample("build", LINT, &["--nostamp"], &["//..."]),
                ],
            )],
        );
        assert_eq!(profiles.profiles.len(), 1);
        assert_eq!(profiles.profiles[0].options, ["--nostamp"]);
    }

    #[test]
    fn builds_that_differ_in_a_starlark_setting_are_different_profiles() {
        let script = with_starlark(
            sample("build", &[], &["--platforms=//p:linux"], &["//..."]),
            &["--@@rules_python+//python/config_settings:bootstrap_impl=script"],
        );
        let system = with_starlark(
            sample("build", &[], &["--platforms=//p:linux"], &["//..."]),
            &["--@@rules_python+//python/config_settings:bootstrap_impl=system_python"],
        );
        let job = job("quality:build", 1, vec![]);
        assert_ne!(profile_of(&job, &script).id, profile_of(&job, &system).id);
    }

    fn job(name: &str, builds: u64, samples: Vec<Sample>) -> JobBuilds {
        JobBuilds {
            name: name.to_string(),
            tenant: String::new(),
            repo_url: "https://git/acme".to_string(),
            builds,
            samples,
        }
    }

    const LINT: &[&str] = &["--output_base=/ob/lint", "--failure_detail_out=/ob/lint/f"];

    #[test]
    fn unshaping_options_do_not_split_a_profile() {
        let profiles = classify(
            24,
            vec![job(
                "lint",
                10,
                vec![
                    sample(
                        "build",
                        LINT,
                        &[
                            "--aspects=//:a",
                            "--build_metadata=COMMIT_SHA=1",
                            "--color=yes",
                            "--jobs=100",
                        ],
                        &["//..."],
                    ),
                    sample(
                        "build",
                        LINT,
                        &[
                            "--aspects=//:a",
                            "--build_metadata=COMMIT_SHA=2",
                            "--nocolor",
                            "--bes_backend=grpc://x",
                        ],
                        &["//foo/..."],
                    ),
                ],
            )],
        );
        assert_eq!(profiles.profiles.len(), 1);
        let profile = &profiles.profiles[0];
        assert_eq!(profile.options, ["--aspects=//:a"]);
        assert_eq!(profile.startup_options, ["--output_base=/ob/lint"]);
        assert_eq!(profile.args, ["--aspects=//:a", "--", "//..."]);
        assert_eq!(profile.bazel, "/bin/bazel-8");
        assert_eq!(profile.builds, 10);
    }

    #[test]
    fn aspects_the_cli_writes_into_bazel_tools_are_left_out_of_the_profile_and_its_replay() {
        let profiles = classify(
            24,
            vec![job(
                "format",
                10,
                vec![
                    sample(
                        "build",
                        LINT,
                        &[
                            "--aspects=@bazel_tools//aspect_e1f8a20334242fdd:aspect.bzl%runinfo",
                            "--output_groups=+aspect_runinfo",
                        ],
                        &["//:format"],
                    ),
                    sample(
                        "build",
                        LINT,
                        &[
                            "--aspects=@@bazel_tools//aspect_0123456789abcdef:aspect.bzl%runinfo",
                            "--output_groups=+aspect_runinfo",
                        ],
                        &["//:format"],
                    ),
                ],
            )],
        );
        assert_eq!(profiles.profiles.len(), 1, "a new CLI must not split it");
        let profile = &profiles.profiles[0];
        assert!(profile.options.is_empty());
        assert_eq!(profile.args, ["--", "//:format"]);
        assert!(shapes_analysis(
            "--aspects=@bazel_tools//tools/foo:aspect.bzl%a"
        ));
    }

    #[test]
    fn the_change_detection_phases_of_a_delivery_share_a_profile_its_release_build_does_not() {
        const DELIVERY: &[&str] = &[
            "--aspects=@bazel_tools//aspect_e1f8a20334242fdd:aspect.bzl%hashsum",
            "--nostamp",
        ];
        let phase = |extra: &[&str]| {
            let options: Vec<&str> = DELIVERY.iter().chain(extra).copied().collect();
            sample("build", LINT, &options, &["//a:publish", "//b:publish"])
        };
        let profiles = classify(
            24,
            vec![job(
                "deploy",
                30,
                vec![
                    phase(&[
                        "--aspects_parameters=nonce=2427139f03a7993638f3f8bda02b369b",
                        "--execution_log_compact_file=/tmp/execlog-out-2792b21d.bin",
                        "--output_groups=+delivery_hash",
                        "--experimental_remote_require_cached",
                        "--remote_grpc_log=/tmp/aspect-deploy-grpc-deploy-deploy.bin",
                    ]),
                    phase(&[
                        "--aspects_parameters=nonce=ba577f1463a4293abeae7ea83c3d6f4a",
                        "--execution_log_compact_file=/tmp/execlog-out-452eb95c.bin",
                    ]),
                    sample(
                        "build",
                        LINT,
                        &[
                            "--stamp",
                            "--output_groups=+aspect_runinfo",
                            "--experimental_build_event_upload_strategy=local",
                        ],
                        &["//a:publish"],
                    ),
                ],
            )],
        );
        assert_eq!(profiles.profiles.len(), 2);
        let change_detection = &profiles.profiles[0];
        assert_eq!(change_detection.builds, 20);
        assert_eq!(change_detection.options, ["--nostamp"]);
        assert_eq!(
            change_detection.args,
            ["--nostamp", "--", "//a:publish", "//b:publish"]
        );
        let release = &profiles.profiles[1];
        assert_eq!(release.builds, 10);
        assert_eq!(release.options, ["--stamp"]);
    }

    #[test]
    fn a_profile_replays_the_download_mode_its_builds_resolve_to() {
        let profiles = classify(
            24,
            vec![job(
                "format",
                10,
                vec![sample(
                    "build",
                    LINT,
                    &[
                        "--remote_download_outputs=minimal",
                        "--remote_download_regex=.*xml",
                        "--remote_download_toplevel",
                    ],
                    &["//:format"],
                )],
            )],
        );
        assert_eq!(profiles.profiles.len(), 1);
        let profile = &profiles.profiles[0];
        assert_eq!(profile.download_outputs, "toplevel");
        assert_eq!(profile.download_regex, [".*xml"]);
        assert!(profile.options.is_empty());
    }

    #[test]
    fn a_profile_shared_by_two_jobs_downloads_what_either_needs() {
        let profiles = classify(
            24,
            vec![
                job(
                    "gazelle",
                    10,
                    vec![sample(
                        "build",
                        LINT,
                        &[
                            "--remote_download_outputs=minimal",
                            "--remote_download_regex=.*log",
                        ],
                        &["//:gazelle"],
                    )],
                ),
                job(
                    "format",
                    10,
                    vec![sample(
                        "build",
                        LINT,
                        &[
                            "--remote_download_outputs=toplevel",
                            "--remote_download_regex=.*xml",
                        ],
                        &["//:format"],
                    )],
                ),
            ],
        );
        assert_eq!(profiles.profiles.len(), 1);
        let profile = &profiles.profiles[0];
        assert_eq!(profile.download_outputs, "toplevel");
        assert_eq!(profile.download_regex, [".*log", ".*xml"]);
    }

    #[test]
    fn without_a_download_option_a_profile_replays_bazels_default() {
        let profiles = classify(
            24,
            vec![job(
                "build",
                10,
                vec![sample("build", LINT, &[], &["//..."])],
            )],
        );
        assert_eq!(profiles.profiles[0].download_outputs, "toplevel");
    }

    #[test]
    fn a_config_is_what_it_expands_to_and_is_not_replayed() {
        let expanded = ["--define=foo=bar", "--output_filter=DONT"];
        let with = profile_of(
            &job("e2e", 1, vec![]),
            &sample(
                "build",
                &[],
                &["--config=ci", expanded[0], expanded[1]],
                &["//..."],
            ),
        );
        let without = profile_of(
            &job("e2e", 1, vec![]),
            &sample("build", &[], &expanded, &["//..."]),
        );
        assert_eq!(with.id, without.id);
        assert_eq!(with.options, expanded);
        assert!(!with.args.iter().any(|arg| arg.starts_with("--config")));
    }

    #[test]
    fn startup_and_shaping_options_split_profiles() {
        let build = &["--output_base=/ob/build"][..];
        let profiles = classify(
            24,
            vec![
                job(
                    "build",
                    4,
                    vec![sample("build", build, &["--config_setting=a"], &["//..."])],
                ),
                job(
                    "test",
                    6,
                    vec![sample("test", build, &["--config_setting=a"], &["//..."])],
                ),
                job(
                    "other",
                    2,
                    vec![sample("build", build, &["--config_setting=b"], &["//..."])],
                ),
                job(
                    "lint",
                    8,
                    vec![sample("build", LINT, &["--config_setting=a"], &["//..."])],
                ),
            ],
        );
        let ids: Vec<_> = profiles.profiles.iter().map(|p| p.id.clone()).collect();
        assert_eq!(ids.len(), 4, "{ids:?}");
        assert_eq!(
            profiles.profiles[0].jobs,
            BTreeMap::from([("lint".to_string(), 8)])
        );
    }

    #[test]
    fn jobs_sharing_a_server_share_a_profile_and_jobs_spread_over_profiles() {
        let a = sample("build", LINT, &["--aspects=//:a"], &["//..."]);
        let b = sample("build", LINT, &["--aspects=//:b"], &["//:fmt"]);
        let profiles = classify(
            24,
            vec![
                job(
                    "lint",
                    100,
                    vec![a.clone(), a.clone(), a.clone(), b.clone()],
                ),
                job("format", 40, vec![b.clone(), b]),
            ],
        );
        assert_eq!(profiles.profiles.len(), 2);
        let top = &profiles.profiles[0];
        assert_eq!(top.builds, 75);
        assert_eq!(top.options, ["--aspects=//:a"]);
        let shared = &profiles.profiles[1];
        assert_eq!(shared.builds, 65);
        assert_eq!(
            shared.jobs,
            BTreeMap::from([("format".to_string(), 40), ("lint".to_string(), 25)])
        );
        let lint = profiles.jobs.iter().find(|j| j.name == "lint").unwrap();
        assert_eq!(lint.profiles.get(&top.id), Some(&0.75));
        assert_eq!(lint.sampled, 4);
    }

    pub(crate) async fn record(
        storage: &BesStorage,
        id: &str,
        tags: &[(&str, &str)],
        output_base: &str,
        minutes_ago: i64,
    ) {
        use rbe_proto::build::bazel::build_event_stream::{
            build_event::Payload, build_finished::ExitCode, BuildEvent, BuildFinished,
            BuildMetadata, BuildStarted, OptionsParsed,
        };
        let at = |t: DateTime<Utc>| {
            Some(prost_types::Timestamp {
                seconds: t.timestamp(),
                nanos: 0,
            })
        };
        let start = Utc::now() - Duration::minutes(minutes_ago);
        let mut metadata: HashMap<String, String> =
            [("REPO_URL".to_string(), "https://git/acme".to_string())].into();
        metadata.extend(tags.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let events = [
            Payload::Started(BuildStarted {
                uuid: id.to_string(),
                command: "build".to_string(),
                workspace_directory: "/ws".to_string(),
                start_time: at(start),
                ..Default::default()
            }),
            Payload::BuildMetadata(BuildMetadata { metadata }),
            Payload::OptionsParsed(OptionsParsed {
                startup_options: vec![format!("--output_base={output_base}")],
                cmd_line: vec!["--jobs=100".to_string(), "--aspects=//:lint".to_string()],
                explicit_cmd_line: vec!["--aspects=//:lint".to_string()],
                ..Default::default()
            }),
            Payload::Finished(BuildFinished {
                exit_code: Some(ExitCode {
                    name: "SUCCESS".to_string(),
                    code: 0,
                }),
                finish_time: at(start + Duration::seconds(30)),
                ..Default::default()
            }),
        ];
        for payload in events {
            let event = BuildEvent {
                payload: Some(payload),
                ..Default::default()
            };
            storage.store_event(id, event).await.unwrap();
        }
        let last = BuildEvent {
            last_message: true,
            ..Default::default()
        };
        storage.store_event(id, last).await.unwrap();
    }

    #[tokio::test]
    async fn profiles_come_from_the_recorded_builds_of_ci_jobs_in_the_window() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = BesStorage::new(crate::BesConfig {
            data_dir: temp.path().to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        for i in 0..6 {
            record(
                &storage,
                &format!("lint-{i}"),
                &[(JOB_NAME_KEY, "quality:lint")],
                "/ob/lint",
                i,
            )
            .await;
        }
        record(&storage, "laptop", &[], "/ob/lint", 1).await;
        for i in 0..6 {
            record(
                &storage,
                &format!("agent-{i}"),
                &[(JOB_NAME_KEY, "quality:lint"), ("REPO_URL", "")],
                "/ob/lint",
                0,
            )
            .await;
        }
        for i in 0..6 {
            record(
                &storage,
                &format!("old-{i}"),
                &[(JOB_NAME_KEY, "nightly")],
                "/ob/nightly",
                60 * 48,
            )
            .await;
        }
        record(&storage, "rare", &[(JOB_NAME_KEY, "rare")], "/ob/rare", 1).await;

        let profiles = warm_profiles(&storage, &WarmQuery::default(), |_| true)
            .await
            .unwrap();
        assert_eq!(profiles.jobs.len(), 1, "{:?}", profiles.jobs);
        assert_eq!(profiles.jobs[0].name, "quality:lint");
        assert_eq!(profiles.jobs[0].builds, 6);
        let [profile] = profiles.profiles.as_slice() else {
            panic!("{:?}", profiles.profiles);
        };
        assert_eq!(profile.startup_options, ["--output_base=/ob/lint"]);
        assert_eq!(profile.options, ["--aspects=//:lint"]);
        assert_eq!(profile.repo_url, "https://git/acme");
        assert_eq!(profile.builds, 6);
        assert_eq!(profile.warmed, None);

        let id = profile.id.clone();
        record(&storage, "replay", &[(PRODUCER_KEY, &id)], "/ob/lint", 0).await;
        let profiles = warm_profiles(&storage, &WarmQuery::default(), |_| true)
            .await
            .unwrap();
        assert_eq!(profiles.profiles.len(), 1);
        assert_eq!(profiles.jobs[0].builds, 6);
        let warmed = profiles.profiles[0].warmed.clone().unwrap();
        assert_eq!(warmed.invocation_id, "replay");
        assert!(warmed.replays);

        let hidden = warm_profiles(&storage, &WarmQuery::default(), |_| false)
            .await
            .unwrap();
        assert!(hidden.profiles.is_empty() && hidden.jobs.is_empty());
    }

    #[test]
    fn a_replay_matches_its_profile_only_with_the_same_server_and_analysis() {
        let job_sample = sample(
            "build",
            LINT,
            &["--aspects=//:a", "--build_metadata=JOB_NAME=lint"],
            &["//..."],
        );
        let profiles = classify(24, vec![job("lint", 3, vec![job_sample])]);
        let profile = &profiles.profiles[0];
        let replay = sample(
            "build",
            LINT,
            &[
                "--aspects=//:a",
                "--build_metadata=FERRIS_PROFILE=x",
                "--color=no",
            ],
            &["//..."],
        );
        assert!(replay_of(profile, &replay.build, replay.inputs).replays);
        let elsewhere = sample(
            "build",
            &["--output_base=/ob/other"],
            &["--aspects=//:a"],
            &["//..."],
        );
        assert!(!replay_of(profile, &elsewhere.build, elsewhere.inputs).replays);
        let reconfigured = sample(
            "build",
            LINT,
            &["--aspects=//:a", "--compilation_mode=opt"],
            &["//..."],
        );
        assert!(!replay_of(profile, &reconfigured.build, reconfigured.inputs).replays);
    }

    #[test]
    fn negated_and_valued_forms_name_the_same_option() {
        assert_eq!(option_name("--nocolor"), "color");
        assert_eq!(option_name("--color=yes"), "color");
        assert_eq!(option_name("--noverbose_failures"), "verbose_failures");
        assert!(shapes_analysis("--nobuild_runfile_links"));
        assert_eq!(
            option_name("--nolegacy_external_runfiles"),
            "nolegacy_external_runfiles"
        );
        assert!(shapes_analysis("--nolegacy_external_runfiles"));
        assert!(!shapes_analysis("--show_timestamps"));
        assert!(!shapes_analysis("--remote_download_outputs=minimal"));
    }
}
