//! `ferris-runner prepare`: what a CI job is, read from the forge's environment,
//! for the steps that set its pod up before the job's script runs: which
//! warm profile serves it (`JOB_NAME` and `REPO_URL`), which commit it
//! builds, which ref brings that commit, and where and as whom to fetch it.
//!
//! GitLab CI and GitHub Actions are read from their own variables; any other
//! runner names the job with the neutral ones. `JOB_NAME` and `REPO_URL`,
//! when set, win over what a forge would say, so a profile keeps its name
//! across forges, and `FERRIS_CLONE_URL` over where to fetch from (a
//! mirror). Tokens are only read, never printed or put in a URL.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

/// How far back a job's fetch goes: enough for the scripts that diff
/// against a recent base, as the producer's own clone does.
const FETCH_DEPTH: &str = "--depth=50";

/// Where the job runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Forge {
    GitLab,
    GitHub,
    Generic,
}

impl Forge {
    fn name(self) -> &'static str {
        match self {
            Forge::GitLab => "gitlab",
            Forge::GitHub => "github",
            Forge::Generic => "generic",
        }
    }
}

/// The job as the pod's set-up needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Job {
    pub(crate) forge: Forge,
    /// The CI job, as the warm profiles are named after it.
    pub(crate) name: String,
    /// The repository as CI names it, the other half of a profile's name.
    pub(crate) repo_url: String,
    pub(crate) commit: String,
    /// The branch the commit is built for, the merge request's source on a
    /// merge request; the producer warms the profiles of the default
    /// branch's head, which it learns from builds that carry it.
    pub(crate) branch: Option<String>,
    /// The ref a shallow fetch brings the commit with.
    pub(crate) fetch_ref: String,
    /// Where to fetch from, without credentials.
    pub(crate) clone_url: String,
    /// The user the fetch authenticates as, when the forge has one.
    pub(crate) git_user: Option<String>,
    /// The variable holding the fetch's token, which is never copied.
    pub(crate) token_var: Option<String>,
}

impl Job {
    /// The job in the environment `var` reads.
    pub(crate) fn detect(var: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let var = |name: &str| var(name).filter(|value| !value.trim().is_empty());
        let required = |name: &str| var(name).with_context(|| format!("{name} is not set"));
        let forge = if var("GITLAB_CI").as_deref() == Some("true") {
            Forge::GitLab
        } else if var("GITHUB_ACTIONS").as_deref() == Some("true") {
            Forge::GitHub
        } else {
            Forge::Generic
        };
        let job = match forge {
            Forge::GitLab => {
                let fetch_ref = match var("CI_MERGE_REQUEST_IID") {
                    Some(iid) => format!("refs/merge-requests/{iid}/head"),
                    None => format!("refs/heads/{}", required("CI_COMMIT_REF_NAME")?),
                };
                Self {
                    forge,
                    name: required("CI_JOB_NAME")?,
                    repo_url: required("CI_PROJECT_URL")?,
                    commit: required("CI_COMMIT_SHA")?,
                    branch: var("CI_COMMIT_BRANCH")
                        .or_else(|| var("CI_MERGE_REQUEST_SOURCE_BRANCH_NAME")),
                    fetch_ref,
                    clone_url: format!(
                        "{}/{}.git",
                        required("CI_SERVER_URL")?.trim_end_matches('/'),
                        required("CI_PROJECT_PATH")?
                    ),
                    git_user: Some("gitlab-ci-token".into()),
                    token_var: Some("CI_JOB_TOKEN".into()),
                }
            }
            Forge::GitHub => {
                let repo_url = format!(
                    "{}/{}",
                    required("GITHUB_SERVER_URL")?.trim_end_matches('/'),
                    required("GITHUB_REPOSITORY")?
                );
                Self {
                    forge,
                    name: required("GITHUB_JOB")?,
                    clone_url: format!("{repo_url}.git"),
                    repo_url,
                    commit: required("GITHUB_SHA")?,
                    branch: var("GITHUB_HEAD_REF").or_else(|| var("GITHUB_REF_NAME")),
                    fetch_ref: required("GITHUB_REF")?,
                    git_user: Some("x-access-token".into()),
                    token_var: Some("GITHUB_TOKEN".into()),
                }
            }
            Forge::Generic => {
                let repo_url = required("REPO_URL")?;
                Self {
                    forge,
                    name: required("JOB_NAME")?,
                    clone_url: var("FERRIS_CLONE_URL").unwrap_or_else(|| repo_url.clone()),
                    repo_url,
                    commit: required("COMMIT_SHA")?,
                    branch: None,
                    fetch_ref: required("FERRIS_FETCH_REF")?,
                    git_user: var("FERRIS_GIT_USER"),
                    token_var: var("FERRIS_GIT_TOKEN").map(|_| "FERRIS_GIT_TOKEN".into()),
                }
            }
        };
        Ok(Self {
            name: var("JOB_NAME").unwrap_or(job.name),
            repo_url: var("REPO_URL").unwrap_or(job.repo_url),
            branch: var("BRANCH_NAME").or(job.branch),
            clone_url: var("FERRIS_CLONE_URL").unwrap_or(job.clone_url),
            ..job
        })
    }

    /// One `key=value` line per field, with the token's variable named and
    /// never its value.
    fn lines(&self) -> Vec<String> {
        let optional = |value: &Option<String>| value.clone().unwrap_or_default();
        vec![
            format!("forge={}", self.forge.name()),
            format!("job_name={}", self.name),
            format!("repo_url={}", self.repo_url),
            format!("commit={}", self.commit),
            format!("branch={}", optional(&self.branch)),
            format!("fetch_ref={}", self.fetch_ref),
            format!("clone_url={}", self.clone_url),
            format!("git_user={}", optional(&self.git_user)),
            format!("token_var={}", optional(&self.token_var)),
        ]
    }
}

/// Where the job works: the generation's checkout, which the pod's warm-up
/// names in `generation_workspace` (`/scratch/workspace`), because that is
/// where the restored server analyzed; else `FERRIS_WORKSPACE`; else
/// `<home>/.cache/builds/<repository name>`, where a cold job clones.
pub(crate) fn workspace(
    generation_workspace: Option<String>,
    configured: Option<String>,
    home: &str,
    repo_url: &str,
) -> PathBuf {
    let trimmed = |value: Option<String>| {
        value
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    trimmed(generation_workspace)
        .or_else(|| trimmed(configured))
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let name = repo_url
                .trim_end_matches('/')
                .trim_end_matches(".git")
                .rsplit('/')
                .next()
                .unwrap_or("workspace");
            Path::new(home).join(".cache/builds").join(name)
        })
}

/// What the checkout found before moving to the job's commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Checkout {
    /// The generation's commit, `None` in a cold job's fresh repository.
    pub(crate) generation_commit: Option<String>,
}

/// Brings `job`'s commit into `workspace` as the user running this: never
/// root, whose files would change the ctimes the restored server recorded
/// and make it reload the packages it had analyzed.
pub(crate) fn checkout(job: &Job, workspace: &Path) -> Result<Checkout> {
    if unsafe { libc::geteuid() } == 0 {
        bail!("ferris-runner prepare checks out as the job's user, not root");
    }
    fetch_into(job, workspace)
}

/// [`checkout`] without the user check. `origin` is the job's clone URL with
/// no token in it; a fetch from it, the job's own scripts' included, gets
/// the token from a credential helper scoped to that URL that reads the
/// forge's variable when git asks, so the token is never written down.
fn fetch_into(job: &Job, workspace: &Path) -> Result<Checkout> {
    if !workspace.join(".git").is_dir() {
        std::fs::create_dir_all(workspace)
            .with_context(|| format!("creating {}", workspace.display()))?;
        git(workspace, &["init", "-q"])?;
    }
    if git(workspace, &["remote", "set-url", "origin", &job.clone_url]).is_err() {
        git(workspace, &["remote", "add", "origin", &job.clone_url])?;
    }
    let scope = format!("credential.{}", job.clone_url);
    let _ = git(
        workspace,
        &["config", "--unset-all", &format!("{scope}.helper")],
    );
    if let Some(token_var) = &job.token_var {
        git(
            workspace,
            &["config", "--add", &format!("{scope}.helper"), ""],
        )?;
        let helper = format!(
            "!f() {{ test \"$1\" = get || exit 0; echo \"password=${{{token_var}}}\"; }}; f"
        );
        git(
            workspace,
            &["config", "--add", &format!("{scope}.helper"), &helper],
        )?;
    }
    if let Some(user) = &job.git_user {
        git(workspace, &["config", &format!("{scope}.username"), user])?;
    }
    let generation_commit = git(workspace, &["rev-parse", "-q", "--verify", "HEAD"]).ok();
    git(
        workspace,
        &["fetch", "-q", FETCH_DEPTH, "origin", &job.fetch_ref],
    )?;
    git(workspace, &["checkout", "-q", "-f", &job.commit])?;
    Ok(Checkout { generation_commit })
}

/// `git -C <dir> <args>`, its trimmed stdout, or an error with its stderr.
fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .context("running git")?;
    if !output.status.success() {
        bail!(
            "git {}: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The directories of the local modules `module_bazel` overrides with
/// `local_path_override(... path = "<dir>" ...)`, trailing `/` removed:
/// what Bazel reads of the directories `.bazelignore` hides from it.
pub(crate) fn local_modules(module_bazel: &str) -> Vec<String> {
    let mut modules = Vec::new();
    let mut overriding = false;
    for line in module_bazel.lines() {
        if line.contains("local_path_override(") {
            overriding = true;
        }
        if overriding {
            if let Some(dir) = path_attribute(line) {
                modules.push(dir.trim_end_matches('/').to_string());
            }
            if line.contains(')') {
                overriding = false;
            }
        }
    }
    modules
}

/// The first `path = "<value>"` of `line` whose `path` is not the end of a
/// longer lowercase or `_` name (`module_path`, `subpath`), with any
/// whitespace around `=`.
fn path_attribute(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let blank = |b: u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c);
    let mut from = 0;
    while let Some(found) = line[from..].find("path") {
        let start = from + found;
        from = start + 1;
        if start > 0 && matches!(bytes[start - 1], b'_' | b'a'..=b'z') {
            continue;
        }
        let mut at = start + "path".len();
        while at < bytes.len() && blank(bytes[at]) {
            at += 1;
        }
        if bytes.get(at) != Some(&b'=') {
            continue;
        }
        at += 1;
        while at < bytes.len() && blank(bytes[at]) {
            at += 1;
        }
        if bytes.get(at) != Some(&b'"') {
            continue;
        }
        if let Some(len) = line[at + 1..].find('"') {
            return Some(&line[at + 1..at + 1 + len]);
        }
    }
    None
}

/// The entries of `bazelignore`: its lines that are neither blank nor a
/// `#` comment, trailing `/` removed, the rest of the line kept as is.
pub(crate) fn ignored_dirs(bazelignore: &str) -> Vec<String> {
    bazelignore
        .lines()
        .filter(|line| {
            let rest = line.trim_start();
            !rest.is_empty() && !rest.starts_with('#')
        })
        .map(|line| line.trim_end_matches('/').to_string())
        .collect()
}

/// The paths of `changed` inside both an ignored directory and a local
/// module: the files Bazel reads that its file watcher never sees, since it
/// skips what `.bazelignore` names.
pub(crate) fn ignored_module_changes(
    changed: &[String],
    modules: &[String],
    ignored: &[String],
) -> Vec<String> {
    let under = |path: &str, dir: &str| {
        path == dir
            || path
                .strip_prefix(dir)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    changed
        .iter()
        .filter(|path| ignored.iter().any(|dir| under(path, dir)))
        .filter(|path| modules.iter().any(|dir| under(path, dir)))
        .cloned()
        .collect()
}

/// [`ignored_module_changes`] between `generation_commit` and `commit` in
/// the checkout `workspace`, with its `MODULE.bazel` and `.bazelignore`.
fn ignored_changes_in(
    workspace: &Path,
    generation_commit: &str,
    commit: &str,
) -> Result<Vec<String>> {
    let read = |name: &str| std::fs::read_to_string(workspace.join(name)).unwrap_or_default();
    let changed: Vec<String> = git(
        workspace,
        &["diff", "--name-only", generation_commit, commit],
    )?
    .lines()
    .map(str::to_string)
    .collect();
    Ok(ignored_module_changes(
        &changed,
        &local_modules(&read("MODULE.bazel")),
        &ignored_dirs(&read(".bazelignore")),
    ))
}

/// Why every Bazel command of the job has to stat every file, if it does:
/// with no generation there is no restored server, and a change to an
/// ignored local module is one the restored server's watcher never saw.
pub(crate) fn sweep_reason(generation_commit: Option<&str>, changes: &[String]) -> Option<String> {
    match (generation_commit, changes.first()) {
        (None, _) => Some("no generation commit".into()),
        (Some(_), Some(first)) => Some(format!(
            "{} files of ignored local modules changed since the generation ({first} ...)",
            changes.len()
        )),
        (Some(_), None) => None,
    }
}

/// What the job's bazelrc gets besides the sweep.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct BazelrcSettings {
    /// The job and repository as build metadata, which the producer learns
    /// the job's warm profile from; off when the repository's own setup
    /// already sends them (`FERRIS_JOB_METADATA=off`).
    pub(crate) metadata: bool,
    /// FerrisRBE's hosts with the credential helper Bazel asks for their
    /// token; none when the runner already configures one
    /// (`FERRIS_JOB_CREDENTIALS=off`) or there is no token to give.
    pub(crate) credentials: Option<(Vec<String>, PathBuf)>,
}

impl BazelrcSettings {
    /// From the environment `var` reads; `own` locates this binary, whose
    /// `get` is the default helper.
    fn from_lookup(
        var: impl Fn(&str) -> Option<String>,
        own: impl FnOnce() -> std::io::Result<PathBuf>,
    ) -> Result<Self> {
        let var = |name: &str| var(name).filter(|value| !value.trim().is_empty());
        let credentials = if var("FERRIS_JOB_CREDENTIALS").as_deref() == Some("off")
            || var("FERRIS_CI_TOKEN").is_none()
        {
            None
        } else {
            let hosts: Vec<String> = match var("FERRIS_JOB_RBE_HOSTS") {
                Some(list) => list
                    .split(',')
                    .map(str::trim)
                    .filter(|host| !host.is_empty())
                    .map(String::from)
                    .collect(),
                None => var("FERRIS_ENDPOINT")
                    .and_then(|endpoint| endpoint_host(&endpoint))
                    .into_iter()
                    .collect(),
            };
            let helper = match var("FERRIS_CREDENTIAL_HELPER") {
                Some(named) => PathBuf::from(named),
                None => own().context("locating this binary for its credential helper")?,
            };
            (!hosts.is_empty()).then_some((hosts, helper))
        };
        Ok(Self {
            metadata: var("FERRIS_JOB_METADATA").as_deref() != Some("off"),
            credentials,
        })
    }
}

/// The host of `grpc://host:port/...`, with or without a scheme.
pub(crate) fn endpoint_host(endpoint: &str) -> Option<String> {
    let rest = endpoint
        .split_once("://")
        .map_or(endpoint, |(_, rest)| rest);
    let host = rest.split(['/', ':']).next()?;
    (!host.is_empty()).then(|| host.to_string())
}

/// `option` as one word of a bazelrc line, which Bazel splits like a shell
/// does: quoted, so a job named `Unit Tests` stays one flag, and on one line.
fn bazelrc_word(option: &str) -> String {
    shell_word(&option.replace(['\n', '\r'], " "))
}

/// The lines `prepare` adds to the job's bazelrc: [`BazelrcSettings`], and
/// `--nowatchfs` when a sweep is due.
pub(crate) fn bazelrc_lines(job: &Job, settings: &BazelrcSettings, sweep: bool) -> Vec<String> {
    let common = |option: String| format!("common {}", bazelrc_word(&option));
    let mut lines = Vec::new();
    if settings.metadata {
        lines.push(common(format!("--build_metadata=JOB_NAME={}", job.name)));
        lines.push(common(format!(
            "--build_metadata=REPO_URL={}",
            job.repo_url
        )));
        lines.push(common(format!(
            "--build_metadata=COMMIT_SHA={}",
            job.commit
        )));
        if let Some(branch) = &job.branch {
            lines.push(common(format!("--build_metadata=BRANCH_NAME={branch}")));
        }
    }
    if let Some((hosts, helper)) = &settings.credentials {
        for host in hosts {
            lines.push(common(format!(
                "--credential_helper={host}={}",
                helper.display()
            )));
        }
    }
    if sweep {
        lines.push("common --nowatchfs".into());
    }
    lines
}

/// Appends `lines` to `bazelrc`, on a line of their own even when the file
/// does not end in one.
fn append_lines(bazelrc: &Path, lines: &[String]) -> Result<()> {
    use std::io::Write as _;
    if lines.is_empty() {
        return Ok(());
    }
    let ends_open = std::fs::read(bazelrc)
        .ok()
        .and_then(|bytes| bytes.last().copied())
        .is_some_and(|last| last != b'\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(bazelrc)
        .with_context(|| format!("opening {}", bazelrc.display()))?;
    if ends_open {
        writeln!(file)?;
    }
    writeln!(file, "{}", lines.join("\n"))?;
    Ok(())
}

/// `value` as one word for a POSIX shell.
fn shell_word(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Everything but the warm-up, which needs root: checks the job out, adds
/// [`bazelrc_lines`] to `bazelrc`, and returns what the job's shell must run
/// after, `cd` into the workspace, since a process cannot move its parent.
fn prepare_in(
    job: &Job,
    workspace: &Path,
    bazelrc: &Path,
    settings: &BazelrcSettings,
) -> Result<String> {
    let found = fetch_into(job, workspace)?;
    let changes = match &found.generation_commit {
        Some(generation) => ignored_changes_in(workspace, generation, &job.commit)?,
        None => Vec::new(),
    };
    let reason = sweep_reason(found.generation_commit.as_deref(), &changes);
    if let Some(reason) = &reason {
        eprintln!("ferris: {reason}: the watcher does not see the change, every Bazel command of this job stats every file");
    }
    append_lines(bazelrc, &bazelrc_lines(job, settings, reason.is_some()))?;
    eprintln!(
        "ferris: {} at {} in {}",
        job.name,
        &job.commit[..job.commit.len().min(12)],
        workspace.display()
    );
    Ok(format!(
        "cd {}\n",
        shell_word(&workspace.display().to_string())
    ))
}

/// `ferris-runner prepare`: the job checked out and its bazelrc written; prints
/// the shell commands the job's shell evaluates (`eval "$(ferris-runner prepare)"`).
/// `ferris-runner prepare --print`: the job this environment describes.
/// `ferris-runner prepare checkout`: its commit in its workspace, printed after.
/// `ferris-runner prepare ignored-changes <GENERATION> <COMMIT>`: the files of
/// ignored local modules that changed between them, in this checkout.
pub(crate) fn run(args: &[String]) -> Result<()> {
    if let [command, generation, commit] = args {
        if command == "ignored-changes" {
            for path in ignored_changes_in(Path::new("."), generation, commit)? {
                println!("{path}");
            }
            return Ok(());
        }
    }
    let var = |name: &str| rbe_core::env::var(name).ok();
    let job = Job::detect(var)?;
    match args {
        [] => {
            if unsafe { libc::geteuid() } == 0 {
                bail!("ferris-runner prepare checks out as the job's user, not root");
            }
            let home = var("HOME").context("HOME is not set")?;
            let workspace = workspace(
                std::fs::read_to_string("/scratch/workspace").ok(),
                var("FERRIS_WORKSPACE"),
                &home,
                &job.repo_url,
            );
            let bazelrc = var("FERRIS_JOB_BAZELRC")
                .map(PathBuf::from)
                .unwrap_or_else(|| Path::new(&home).join(".bazelrc"));
            let settings = BazelrcSettings::from_lookup(var, std::env::current_exe)?;
            print!("{}", prepare_in(&job, &workspace, &bazelrc, &settings)?);
            Ok(())
        }
        [flag] if flag == "--print" => {
            for line in job.lines() {
                println!("{line}");
            }
            Ok(())
        }
        [command] if command == "checkout" => {
            let workspace = workspace(
                std::fs::read_to_string("/scratch/workspace").ok(),
                var("FERRIS_WORKSPACE"),
                &var("HOME").context("HOME is not set")?,
                &job.repo_url,
            );
            let found = checkout(&job, &workspace)?;
            println!("workspace={}", workspace.display());
            println!(
                "generation_commit={}",
                found.generation_commit.unwrap_or_default()
            );
            Ok(())
        }
        _ => bail!(
            "ferris-runner prepare takes nothing, --print, checkout or ignored-changes <GENERATION> <COMMIT>"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODULE_BAZEL: &str = r#"bazel_dep(name = "rules_python", version = "2.0.2")
local_path_override(
    module_name = "pruner",
    path = "bazel/linters/pruner",
)
archive_override(module_name = "x", strip_prefix = "x", urls = ["https://example.com/path"])
local_path_override(module_name = "rules_pio", path= "bazel/rules_pio/" )
local_path_override(
    module_name = "decoy",
    module_path = "not/this",
    path = "bazel/decoy",
)
git_override(module_name = "y", remote = "r")
path = "outside/any/override"
"#;

    const BAZELIGNORE: &str = "# local modules\nbazel/linters/pruner\nbazel/rules_pio/\n  # indented comment\n\nnode_modules\nbazel/decoy\n";

    #[test]
    fn the_sweep_says_why_as_ferris_job_prepare_sh_does() {
        assert_eq!(
            sweep_reason(None, &[]).as_deref(),
            Some("no generation commit")
        );
        assert_eq!(sweep_reason(Some("abc"), &[]), None);
        let changes = [
            "bazel/kubernetes/a".to_string(),
            "bazel/kubernetes/b".to_string(),
        ];
        assert_eq!(
            sweep_reason(Some("abc"), &changes).as_deref(),
            Some("2 files of ignored local modules changed since the generation (bazel/kubernetes/a ...)")
        );
    }

    #[test]
    fn the_bazelrc_carries_the_profiles_name_unless_the_repository_sends_it() {
        let mut job = Job::detect(env(GITLAB_BRANCH)).unwrap();
        job.name = "Unit Tests\nnext".into();
        let all = BazelrcSettings {
            metadata: true,
            credentials: Some((
                vec!["rbe.example.com".into()],
                "/usr/local/bin/ferris-runner".into(),
            )),
        };
        assert_eq!(
            bazelrc_lines(&job, &all, true),
            [
                "common '--build_metadata=JOB_NAME=Unit Tests next'",
                "common '--build_metadata=REPO_URL=https://git.example.com/acme/monorepo'",
                "common '--build_metadata=COMMIT_SHA=41754595d366b543326a25f9d027291280ec0306'",
                "common '--build_metadata=BRANCH_NAME=main'",
                "common '--credential_helper=rbe.example.com=/usr/local/bin/ferris-runner'",
                "common --nowatchfs",
            ]
        );
        assert!(bazelrc_lines(&job, &BazelrcSettings::default(), false).is_empty());
        assert_eq!(shell_word("/w/it's"), r#"'/w/it'\''s'"#);
    }

    #[test]
    fn credentials_go_to_ferrisrbes_hosts_only_with_a_token_to_give() {
        let own = || Ok(PathBuf::from("/usr/local/bin/ferris-runner"));
        let with = |pairs: &'static [(&'static str, &'static str)]| {
            BazelrcSettings::from_lookup(env(pairs), own).unwrap()
        };
        assert_eq!(
            with(&[
                ("FERRIS_CI_TOKEN", "t"),
                ("FERRIS_ENDPOINT", "grpcs://rbe.example.com:443")
            ]),
            BazelrcSettings {
                metadata: true,
                credentials: Some((
                    vec!["rbe.example.com".into()],
                    "/usr/local/bin/ferris-runner".into()
                )),
            }
        );
        assert_eq!(
            with(&[
                ("FERRIS_CI_TOKEN", "t"),
                ("FERRIS_JOB_RBE_HOSTS", "a.example.com, b.example.com"),
                ("FERRIS_CREDENTIAL_HELPER", "/etc/rbe/helper"),
            ])
            .credentials,
            Some((
                vec!["a.example.com".into(), "b.example.com".into()],
                "/etc/rbe/helper".into()
            ))
        );
        assert_eq!(
            with(&[("FERRIS_ENDPOINT", "grpc://rbe:9094")]).credentials,
            None
        );
        let cosmos = with(&[
            ("FERRIS_CI_TOKEN", "t"),
            ("FERRIS_ENDPOINT", "grpc://rbe:9094"),
            ("FERRIS_JOB_CREDENTIALS", "off"),
            ("FERRIS_JOB_METADATA", "off"),
        ]);
        assert_eq!(cosmos, BazelrcSettings::default());
    }

    #[test]
    fn an_append_starts_on_a_line_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let bazelrc = dir.path().join("bazelrc");
        std::fs::write(&bazelrc, "common --watchfs").unwrap();
        append_lines(&bazelrc, &["common --nowatchfs".into()]).unwrap();
        append_lines(&bazelrc, &[]).unwrap();
        append_lines(&dir.path().join("new"), &["common --a".into()]).unwrap();
        assert_eq!(
            std::fs::read_to_string(&bazelrc).unwrap(),
            "common --watchfs\ncommon --nowatchfs\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("new")).unwrap(),
            "common --a\n"
        );
    }

    #[test]
    fn prepare_checks_out_appends_to_the_bazelrc_and_tells_the_shell_where_to_go() {
        if !has_git() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin");
        std::fs::create_dir(&origin).unwrap();
        let (first, second) = upstream(&origin);
        let workspace = dir.path().join("ws");
        let bazelrc = dir.path().join("bazelrc");
        std::fs::write(&bazelrc, "common --watchfs\n").unwrap();

        fetch_into(&job_at(&origin, &first), &workspace).unwrap();
        let metadata = BazelrcSettings {
            metadata: true,
            credentials: None,
        };
        let shell = prepare_in(&job_at(&origin, &second), &workspace, &bazelrc, &metadata).unwrap();
        assert_eq!(
            shell,
            format!("cd {}\n", shell_word(&workspace.display().to_string()))
        );
        assert_eq!(git(&workspace, &["rev-parse", "HEAD"]).unwrap(), second);
        assert_eq!(
            std::fs::read_to_string(&bazelrc).unwrap(),
            format!("common --watchfs\ncommon '--build_metadata=JOB_NAME=quality:build'\ncommon '--build_metadata=REPO_URL=https://git.example.com/acme'\ncommon '--build_metadata=COMMIT_SHA={second}'\ncommon '--build_metadata=BRANCH_NAME=main'\n")
        );

        let cold = dir.path().join("cold");
        prepare_in(
            &job_at(&origin, &second),
            &cold,
            &bazelrc,
            &BazelrcSettings::default(),
        )
        .unwrap();
        assert!(std::fs::read_to_string(&bazelrc)
            .unwrap()
            .ends_with("BRANCH_NAME=main'\ncommon --nowatchfs\n"));
    }

    #[test]
    fn local_modules_are_the_paths_of_local_path_overrides() {
        assert_eq!(
            local_modules(MODULE_BAZEL),
            ["bazel/linters/pruner", "bazel/rules_pio", "bazel/decoy"]
        );
        assert_eq!(path_attribute(r#"  subpath = "a", path = "b""#), Some("b"));
        assert_eq!(path_attribute(r#"Xpath="c""#), Some("c"));
        assert_eq!(path_attribute(r#"path = unquoted"#), None);
    }

    #[test]
    fn only_files_of_an_ignored_local_module_are_changes_the_watcher_misses() {
        let changed: Vec<String> = [
            "bazel/linters/pruner/src/main.rs",
            "bazel/rules_pio/defs.bzl",
            "bazel/rules_pioneer/x",
            "node_modules/a/index.js",
            "bazel/decoy",
            "apps/api/views.py",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            ignored_module_changes(
                &changed,
                &local_modules(MODULE_BAZEL),
                &ignored_dirs(BAZELIGNORE)
            ),
            [
                "bazel/linters/pruner/src/main.rs",
                "bazel/rules_pio/defs.bzl",
                "bazel/decoy"
            ]
        );
    }

    #[test]
    fn the_generations_workspace_wins_and_a_cold_one_is_named_after_the_repository() {
        let home = "/home/podman";
        let repo = "https://git.example.com/acme/monorepo";
        assert_eq!(
            workspace(
                Some("/home/podman/.cache/ws\n".into()),
                Some("/w".into()),
                home,
                repo
            ),
            PathBuf::from("/home/podman/.cache/ws")
        );
        assert_eq!(
            workspace(None, Some("/w".into()), home, repo),
            PathBuf::from("/w")
        );
        assert_eq!(
            workspace(None, None, home, repo),
            PathBuf::from("/home/podman/.cache/builds/monorepo")
        );
        assert_eq!(
            workspace(
                Some(" ".into()),
                None,
                home,
                "https://github.com/acme/mono.git"
            ),
            PathBuf::from("/home/podman/.cache/builds/mono")
        );
    }

    /// Whether git is here to test with: the remote workers run without it,
    /// and the privileged job (`RBE_PRIVILEGED_TESTS`) must have it.
    fn has_git() -> bool {
        let found = Command::new("git").arg("--version").output().is_ok();
        assert!(
            found || std::env::var_os("RBE_PRIVILEGED_TESTS").is_none(),
            "git is missing"
        );
        if !found {
            eprintln!("skipped: no git on this machine");
        }
        found
    }

    /// A repository with two commits on `main`, and their ids.
    fn upstream(dir: &Path) -> (String, String) {
        let run = |args: &[&str]| git(dir, args).unwrap();
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(dir.join("a"), "1").unwrap();
        run(&["add", "a"]);
        run(&["commit", "-q", "-m", "one"]);
        let first = run(&["rev-parse", "HEAD"]);
        std::fs::write(dir.join("a"), "2").unwrap();
        run(&["commit", "-q", "-am", "two"]);
        (first, run(&["rev-parse", "HEAD"]))
    }

    fn job_at(origin: &Path, commit: &str) -> Job {
        Job {
            forge: Forge::GitLab,
            name: "quality:build".into(),
            repo_url: "https://git.example.com/acme".into(),
            commit: commit.into(),
            branch: Some("main".into()),
            fetch_ref: "refs/heads/main".into(),
            clone_url: format!("file://{}", origin.display()),
            git_user: Some("gitlab-ci-token".into()),
            token_var: Some("CI_JOB_TOKEN".into()),
        }
    }

    #[test]
    fn a_cold_job_clones_its_commit_and_a_warm_one_moves_the_generation_to_it() {
        if !has_git() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin");
        std::fs::create_dir(&origin).unwrap();
        let (first, second) = upstream(&origin);

        let cold = dir.path().join("cold");
        let found = fetch_into(&job_at(&origin, &second), &cold).unwrap();
        assert_eq!(found.generation_commit, None);
        assert_eq!(git(&cold, &["rev-parse", "HEAD"]).unwrap(), second);

        let warm = dir.path().join("warm");
        fetch_into(&job_at(&origin, &first), &warm).unwrap();
        let found = fetch_into(&job_at(&origin, &second), &warm).unwrap();
        assert_eq!(found.generation_commit.as_deref(), Some(first.as_str()));
        assert_eq!(std::fs::read_to_string(warm.join("a")).unwrap(), "2");
    }

    #[test]
    fn the_token_is_asked_for_when_git_needs_it_and_never_written() {
        if !has_git() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin");
        std::fs::create_dir(&origin).unwrap();
        let (_, second) = upstream(&origin);
        let checkout = dir.path().join("ws");
        let job = job_at(&origin, &second);
        fetch_into(&job, &checkout).unwrap();
        fetch_into(&job, &checkout).unwrap();

        assert_eq!(
            git(&checkout, &["remote", "get-url", "origin"]).unwrap(),
            job.clone_url
        );
        let config = std::fs::read_to_string(checkout.join(".git/config")).unwrap();
        assert!(config.contains("${CI_JOB_TOKEN}"), "{config}");
        assert_eq!(config.matches("helper =").count(), 2, "{config}");

        let filled = Command::new("git")
            .arg("-C")
            .arg(&checkout)
            .args(["credential", "fill"])
            .env("CI_JOB_TOKEN", "s3cret")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write as _;
                let url = format!("url={}\n\n", job.clone_url);
                child.stdin.take().unwrap().write_all(url.as_bytes())?;
                child.wait_with_output()
            })
            .unwrap();
        let answer = String::from_utf8_lossy(&filled.stdout);
        assert!(answer.contains("username=gitlab-ci-token"), "{answer}");
        assert!(answer.contains("password=s3cret"), "{answer}");
        assert!(!config.contains("s3cret"));
    }

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    const GITLAB_BRANCH: &[(&str, &str)] = &[
        ("GITLAB_CI", "true"),
        ("CI_JOB_NAME", "quality:build"),
        ("CI_PROJECT_URL", "https://git.example.com/acme/monorepo"),
        ("CI_COMMIT_SHA", "41754595d366b543326a25f9d027291280ec0306"),
        ("CI_COMMIT_REF_NAME", "main"),
        ("CI_COMMIT_BRANCH", "main"),
        ("CI_SERVER_URL", "https://git.example.com"),
        ("CI_PROJECT_PATH", "acme/monorepo"),
        ("CI_JOB_TOKEN", "secret"),
    ];

    #[test]
    fn a_gitlab_job_reads_as_ferris_job_prepare_sh_does() {
        let job = Job::detect(env(GITLAB_BRANCH)).unwrap();
        assert_eq!(
            job,
            Job {
                forge: Forge::GitLab,
                name: "quality:build".into(),
                repo_url: "https://git.example.com/acme/monorepo".into(),
                commit: "41754595d366b543326a25f9d027291280ec0306".into(),
                branch: Some("main".into()),
                fetch_ref: "refs/heads/main".into(),
                clone_url: "https://git.example.com/acme/monorepo.git".into(),
                git_user: Some("gitlab-ci-token".into()),
                token_var: Some("CI_JOB_TOKEN".into()),
            }
        );
        assert!(job.lines().iter().all(|line| !line.contains("secret")));

        let merge_request = |name: &str| {
            if name == "CI_MERGE_REQUEST_IID" {
                Some("5122".to_string())
            } else {
                env(GITLAB_BRANCH)(name)
            }
        };
        assert_eq!(
            Job::detect(merge_request).unwrap().fetch_ref,
            "refs/merge-requests/5122/head"
        );
        let merge_request_pipeline = |name: &str| match name {
            "CI_COMMIT_BRANCH" => None,
            "CI_MERGE_REQUEST_SOURCE_BRANCH_NAME" => Some("feature".to_string()),
            _ => env(GITLAB_BRANCH)(name),
        };
        assert_eq!(
            Job::detect(merge_request_pipeline)
                .unwrap()
                .branch
                .as_deref(),
            Some("feature")
        );
    }

    #[test]
    fn a_github_job_reads_its_own_variables() {
        let job = Job::detect(env(&[
            ("GITHUB_ACTIONS", "true"),
            ("GITHUB_JOB", "build"),
            ("GITHUB_SERVER_URL", "https://github.com"),
            ("GITHUB_REPOSITORY", "acme/monorepo"),
            ("GITHUB_SHA", "abc"),
            ("GITHUB_REF", "refs/pull/7/merge"),
        ]))
        .unwrap();
        assert_eq!(job.forge, Forge::GitHub);
        assert_eq!(job.name, "build");
        assert_eq!(job.repo_url, "https://github.com/acme/monorepo");
        assert_eq!(job.clone_url, "https://github.com/acme/monorepo.git");
        assert_eq!(job.fetch_ref, "refs/pull/7/merge");
        assert_eq!(job.git_user.as_deref(), Some("x-access-token"));
        assert_eq!(job.branch, None);

        let mirrored = |name: &str| match name {
            "GITHUB_ACTIONS" => Some("true".to_string()),
            "GITHUB_JOB" => Some("build".to_string()),
            "GITHUB_SERVER_URL" => Some("https://github.com".to_string()),
            "GITHUB_REPOSITORY" => Some("acme/monorepo".to_string()),
            "GITHUB_SHA" => Some("abc".to_string()),
            "GITHUB_REF" => Some("refs/heads/main".to_string()),
            "FERRIS_CLONE_URL" => Some("https://mirror.example.com/monorepo.git".to_string()),
            _ => None,
        };
        let job = Job::detect(|name: &str| match name {
            "GITHUB_REF_NAME" => Some("main".to_string()),
            _ => mirrored(name),
        })
        .unwrap();
        assert_eq!(job.branch.as_deref(), Some("main"));
        assert_eq!(job.clone_url, "https://mirror.example.com/monorepo.git");
        assert_eq!(job.repo_url, "https://github.com/acme/monorepo");
    }

    #[test]
    fn the_neutral_names_win_and_a_generic_runner_needs_them() {
        let renamed = |name: &str| match name {
            "JOB_NAME" => Some("build".to_string()),
            _ => env(GITLAB_BRANCH)(name),
        };
        let job = Job::detect(renamed).unwrap();
        assert_eq!((job.forge, job.name.as_str()), (Forge::GitLab, "build"));

        let generic = Job::detect(env(&[
            ("JOB_NAME", "build"),
            ("REPO_URL", "https://git.example.com/acme"),
            ("COMMIT_SHA", "abc"),
            ("FERRIS_FETCH_REF", "refs/heads/main"),
        ]))
        .unwrap();
        assert_eq!(generic.forge, Forge::Generic);
        assert_eq!(generic.clone_url, "https://git.example.com/acme");
        assert_eq!(generic.token_var, None);
        assert_eq!(generic.branch, None);
        let named = |name: &str| match name {
            "BRANCH_NAME" => Some("main".to_string()),
            _ => env(GITLAB_BRANCH)(name),
        };
        assert_eq!(Job::detect(named).unwrap().branch.as_deref(), Some("main"));

        let error = Job::detect(env(&[("JOB_NAME", "build")])).unwrap_err();
        assert!(error.to_string().contains("REPO_URL"), "{error}");
    }
}
